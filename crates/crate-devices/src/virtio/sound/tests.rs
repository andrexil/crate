// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::sync::Mutex;

use crate_core::irq::{IrqLine, LevelRecorder};
use crate_core::memory::GuestMemory;
use crate_core::run::StopReason;

use super::super::queue::{QueueConfig, testing::*};
use super::*;

const RESPONSE: u64 = DATA + 256;
const AUDIO: u64 = DATA + 4096;
const STATUS: u64 = DATA + 0x20000;
const TX_AVAIL: u64 = RAM_BASE + 0x5000;
const PARAMS: [u32; 6] = [SET_PARAMS, 0, 3840, 1920, 0, 0x70502];

struct Guest {
    mem: Arc<GuestMemory>,
    control: Driver,
    tx: Driver,
    stream: Stream,
    output: Output,
    samples: Arc<Mutex<Vec<i16>>>,
    now: Instant,
}

fn activation(mem: Arc<GuestMemory>) -> (Activation, Driver) {
    let tx = QueueConfig {
        size: 32,
        ready: true,
        desc: TX_AVAIL - 4096,
        driver: TX_AVAIL,
        device: TX_AVAIL + 4096,
    };
    let queues = [
        config(32),
        QueueConfig::default(),
        tx,
        QueueConfig::default(),
    ]
    .map(|cfg| Queue::new(mem.clone(), cfg));
    let interrupt = Interrupt::new(IrqLine::new(Arc::new(LevelRecorder::default()), 0));
    (
        Activation {
            memory: mem.clone(),
            queues: Vec::from(queues),
            interrupt,
            features: F_VERSION_1,
        },
        Driver::at(mem, tx),
    )
}

impl Guest {
    fn new() -> Self {
        let mem = memory();
        let (activation, tx) = activation(mem.clone());
        let samples = Arc::new(Mutex::new(Vec::new()));
        let seen = samples.clone();
        Self {
            stream: Stream::new(activation).unwrap(),
            tx,
            control: Driver::new(mem.clone(), 32),
            mem,
            samples,
            output: Arc::new(move |s| seen.lock().unwrap().extend_from_slice(s)),
            now: Instant::now(),
        }
    }

    fn step(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        self.stream.service(&self.output, self.now);
    }

    fn command(&mut self, words: &[u32]) -> u32 {
        for (i, word) in words.iter().enumerate() {
            self.mem.write_u32(DATA + 4 * i as u64, *word).unwrap();
        }
        let head = self.control.offer(&[
            (DATA, words.len() as u32 * 4, false),
            (RESPONSE, 4, true),
            (RESPONSE + 4, 32, true),
        ]);
        self.step(0);
        let status = self.mem.read_u32(RESPONSE).unwrap();
        let len = if words[0] == PCM_INFO && status == OK {
            36
        } else {
            4
        };
        assert_eq!(self.control.take_used(), Some((head, len)));
        status
    }

    fn prepare(&mut self) {
        assert_eq!(self.command(&PARAMS), OK);
        assert_eq!(self.command(&[PREPARE, 0]), OK);
    }

    fn offer(&mut self, len: u32, offset: u64) -> u16 {
        self.tx.offer(&[
            (AUDIO, 4, false),
            (AUDIO + 4, len, false),
            (STATUS + offset, 8, true),
        ])
    }
}

#[test]
fn advertises_one_output_and_checks_all_request_fields() {
    let mut g = Guest::new();
    assert_eq!(g.command(&[PCM_INFO, 0, 1, 32]), OK);
    assert_eq!(g.mem.read_u64(RESPONSE + 12).unwrap(), 1 << 5);
    assert_eq!(g.mem.read_u64(RESPONSE + 20).unwrap(), 1 << 7);
    assert_eq!(g.mem.read_u32(RESPONSE + 28).unwrap(), 0x20200);
    assert_eq!(g.command(&[PCM_INFO, 1, 1, 32]), BAD_MSG);
    assert_eq!(g.command(&[PCM_INFO, 0, 2, 32]), BAD_MSG);
    assert_eq!(g.command(&[PCM_INFO, 0, 1, 64]), BAD_MSG);
    assert_eq!(g.command(&[0x200]), NOT_SUPP);
    assert_eq!(g.command(&[SET_PARAMS]), BAD_MSG);
    assert_eq!(g.command(&[SET_PARAMS, 0, 0, 0, 0, 0, 0]), BAD_MSG);
    for (field, value, expected) in [
        (1, 1, BAD_MSG),
        (2, 0, BAD_MSG),
        (2, 3, BAD_MSG),
        (2, 192000, NOT_SUPP),
        (3, 0, BAD_MSG),
        (3, 6, BAD_MSG),
        (4, 1, NOT_SUPP),
        (5, 0x60502, NOT_SUPP),
        (5, 0x70501, NOT_SUPP),
        (5, 0x71102, NOT_SUPP),
        (5, 0x1070502, BAD_MSG),
    ] {
        let mut params = PARAMS;
        params[field] = value;
        assert_eq!(g.command(&params), expected, "{field} = {value}");
    }
    assert_eq!(g.command(&[START, 0]), BAD_MSG);
    assert_eq!(g.command(&[PREPARE, 0]), BAD_MSG);
    g.prepare();
    assert_eq!(g.command(&[START, 0]), OK);
    assert_eq!(g.command(&PARAMS), BAD_MSG);
    assert_eq!(g.command(&[RELEASE, 0]), BAD_MSG);
}

#[test]
fn paces_a_split_period_and_honors_interrupt_suppression() {
    let mut g = Guest::new();
    g.mem.write_u16(AVAIL, 1).unwrap();
    g.prepare();
    assert_eq!(g.stream.interrupt.status(), 0);
    let samples: Vec<i16> = (-480i16..480).collect();
    let bytes: Vec<_> = samples.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.mem.write(AUDIO + 4, &bytes).unwrap();
    let head = g.tx.offer(&[
        (AUDIO, 7, false),
        (AUDIO + 7, 1917, false),
        (STATUS, 3, true),
        (STATUS + 3, 5, true),
    ]);
    g.step(100);
    assert!(g.samples.lock().unwrap().is_empty());
    assert_eq!(g.tx.take_used(), None);
    assert_eq!(g.command(&[START, 0]), OK);
    assert_eq!(g.samples.lock().unwrap().len(), 480);
    g.step(3);
    assert_eq!(g.samples.lock().unwrap().len(), 480);
    g.step(3); // One ms late. The completion stays due at 10 ms.
    assert_eq!(*g.samples.lock().unwrap(), samples);
    g.step(3);
    assert_eq!(g.tx.take_used(), None);
    assert_eq!(g.stream.interrupt.status(), 0);
    g.step(1);
    assert_eq!(g.tx.take_used(), Some((head, 8)));
    assert_eq!(g.mem.read_u64(STATUS).unwrap(), OK as u64);
    assert_ne!(g.stream.interrupt.status(), 0);
    assert!(g.stream.next.is_none());
    g.step(1000);
    assert_eq!(*g.samples.lock().unwrap(), samples);
    assert_eq!(g.tx.take_used(), None);
    g.stream.interrupt.acknowledge(u32::MAX);
    g.mem.write_u16(TX_AVAIL, 1).unwrap();
    let short = g.offer(4, 8);
    g.step(0);
    g.step(1);
    assert_eq!(g.tx.take_used(), Some((short, 8)));
    assert_eq!(g.stream.interrupt.status(), 0);
}

#[test]
fn pause_retains_progress_and_release_retires_all_buffers() {
    let mut g = Guest::new();
    g.prepare();
    let first = g.offer(1920, 0);
    let second = g.offer(1920, 8);
    assert_eq!(g.command(&[START, 0]), OK);
    assert_eq!(g.command(&[STOP, 0]), OK);
    g.step(200);
    assert_eq!(g.samples.lock().unwrap().len(), 480);
    assert_eq!(g.tx.take_used(), None);
    assert_eq!(g.command(&[START, 0]), OK);
    assert_eq!(g.samples.lock().unwrap().len(), 960);
    assert_eq!(g.command(&[STOP, 0]), OK);
    assert_eq!(g.command(&[RELEASE, 0]), OK);
    assert_eq!(g.tx.take_used(), Some((first, 8)));
    assert_eq!(g.tx.take_used(), Some((second, 8)));
    assert_eq!(g.command(&[PREPARE, 0]), OK);
    assert_eq!(g.command(&[START, 0]), OK);
    g.step(100);
    assert_eq!(g.samples.lock().unwrap().len(), 960);
}

#[test]
fn malformed_transfers_do_not_reach_the_sink() {
    let mut g = Guest::new();
    g.prepare();
    let wrong_id = g.offer(4, 0);
    g.mem.write_u32(AUDIO, 1).unwrap();
    let long = g.offer(u32::MAX, 8);
    let partial = g.offer(3, 16);
    let outside = g.tx.offer(&[(0, 8, false), (STATUS + 24, 8, true)]);
    let truncated = g.tx.offer(&[(AUDIO, 8, false), (STATUS + 32, 4, true)]);
    assert_eq!(g.command(&[START, 0]), OK);
    for (i, head) in [wrong_id, long, partial, outside].iter().enumerate() {
        assert_eq!(g.tx.take_used(), Some((*head, 8)));
        assert_eq!(
            g.mem.read_u64(STATUS + i as u64 * 8).unwrap(),
            IO_ERR as u64
        );
    }
    assert_eq!(g.tx.take_used(), Some((truncated, 0)));
    assert!(g.samples.lock().unwrap().is_empty());
}

#[test]
fn worker_wakes_and_reset_discards_the_old_rings() {
    let run = Arc::new(RunControl::new());
    let mut device = Sound::new(Arc::new(|_| {}), run.clone()).unwrap();
    assert_eq!(device.device_id(), 25);
    assert_eq!(device.queue_max_sizes().len(), 4);
    let mut config = [0xff; 16];
    device.read_config(0, &mut config);
    assert_eq!(config[4], 1);
    config[4] = 0;
    assert_eq!(config, [0; 16]);
    for _ in 0..2 {
        let mem = memory();
        let (a, mut tx) = activation(mem.clone());
        let mut control = Driver::new(mem.clone(), 32);
        device.activate(a);
        for (i, w) in PARAMS.into_iter().enumerate() {
            mem.write_u32(DATA + 4 * i as u64, w).unwrap();
        }
        mem.write_u32(DATA + 32, PREPARE).unwrap();
        control.offer(&[(DATA, 24, false), (RESPONSE, 4, true)]);
        control.offer(&[(DATA + 32, 8, false), (RESPONSE + 4, 4, true)]);
        device.notify(0);
        let start = Instant::now();
        for _ in 0..2 {
            while control.take_used().is_none() {
                assert!(start.elapsed() < Duration::from_secs(3));
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert_eq!(mem.read_u32(RESPONSE + 4).unwrap(), OK);
        tx.offer(&[(AUDIO, 48, false), (STATUS, 8, true)]);
        device.notify(2);
        device.reset();
        assert_eq!(tx.take_used(), None);
    }
    run.stop(StopReason::Killed);
    device.reset();
}

#[test]
fn short_control_headers_and_responses_do_not_change_stream_state() {
    let mut g = Guest::new();
    for (request, response) in [(0, 4), (1, 4), (3, 4), (24, 3)] {
        g.control
            .offer(&[(DATA, request, false), (RESPONSE, response, true)]);
        g.step(0);
        let len = g.control.take_used().unwrap().1;
        if response == 4 {
            assert_eq!(len, 4);
            assert_eq!(g.mem.read_u32(RESPONSE).unwrap(), BAD_MSG);
        } else {
            assert_eq!(len, 0);
        }
        assert!(g.stream.state == State::Idle);
    }
}

#[test]
fn reset_waits_for_callback_and_abandons_remaining_audio() {
    let run = Arc::new(RunControl::new());
    let (entered, called) = mpsc::sync_channel(1);
    let (proceed, wait) = mpsc::sync_channel(1);
    let wait = Mutex::new(wait);
    let mut device = Sound::new(
        Arc::new(move |_| {
            entered.try_send(()).unwrap();
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
        }),
        run,
    )
    .unwrap();

    let mem = memory();
    let (a, mut tx) = activation(mem.clone());
    let mut control = Driver::new(mem.clone(), 32);
    for (i, w) in PARAMS.into_iter().enumerate() {
        mem.write_u32(DATA + 4 * i as u64, w).unwrap();
    }
    mem.write_u32(DATA + 32, PREPARE).unwrap();
    mem.write_u32(DATA + 40, START).unwrap();
    for (offset, size) in [(0, 24), (32, 8), (40, 8)] {
        control.offer(&[(DATA + offset, size, false), (RESPONSE + offset, 4, true)]);
    }
    tx.offer(&[(AUDIO, 1924, false), (STATUS, 8, true)]);
    device.activate(a);
    called.recv_timeout(Duration::from_secs(3)).unwrap();

    let (done, reset) = mpsc::sync_channel(1);
    thread::scope(|scope| {
        scope.spawn(|| {
            device.reset();
            done.send(()).unwrap();
        });
        assert_eq!(
            reset.recv_timeout(Duration::from_millis(5)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        proceed.send(()).unwrap();
        reset.recv_timeout(Duration::from_secs(3)).unwrap();
    });
    assert_eq!(tx.take_used(), None);
    assert!(called.try_recv().is_err());
}
