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
const RX_AVAIL: u64 = RAM_BASE + 0xa000;
const CAPTURE_DATA: u64 = DATA + 0x8000;
const CAPTURE_STATUS: u64 = DATA + 0x21000;
const PARAMS: [u32; 6] = [SET_PARAMS, 0, 3840, 1920, 0, 0x70502];
const CAPTURE_PARAMS: [u32; 6] = [SET_PARAMS, 1, 3840, 1920, 0, 0x70502];

struct Guest {
    mem: Arc<GuestMemory>,
    control: Driver,
    tx: Driver,
    rx: Driver,
    card: Card,
    audio: Audio,
    samples: Arc<Mutex<Vec<i16>>>,
    input_frames: Arc<Mutex<usize>>,
    now: Instant,
}

fn activation(mem: Arc<GuestMemory>) -> (Activation, Driver, Driver) {
    let tx = QueueConfig {
        size: 32,
        ready: true,
        desc: TX_AVAIL - 4096,
        driver: TX_AVAIL,
        device: TX_AVAIL + 4096,
    };
    let rx = QueueConfig {
        size: 16,
        ready: true,
        desc: RX_AVAIL - 4096,
        driver: RX_AVAIL,
        device: RX_AVAIL + 4096,
    };
    let queues =
        [config(32), QueueConfig::default(), tx, rx].map(|cfg| Queue::new(mem.clone(), cfg));
    let interrupt = Interrupt::new(IrqLine::new(Arc::new(LevelRecorder::default()), 0));
    (
        Activation {
            memory: mem.clone(),
            queues: Vec::from(queues),
            interrupt,
            features: F_VERSION_1,
        },
        Driver::at(mem.clone(), tx),
        Driver::at(mem, rx),
    )
}

impl Guest {
    fn new() -> Self {
        let mem = memory();
        let (activation, tx, rx) = activation(mem.clone());
        let samples = Arc::new(Mutex::new(Vec::new()));
        let seen = samples.clone();
        let input_frames = Arc::new(Mutex::new(0usize));
        let counted = input_frames.clone();
        let next = Arc::new(Mutex::new(0i16));
        let audio = Audio {
            output: Some(Arc::new(move |s| seen.lock().unwrap().extend_from_slice(s))),
            input: Some(Arc::new(move |out: &mut [i16]| {
                *counted.lock().unwrap() += out.len() / 2;
                let mut value = next.lock().unwrap();
                for sample in out {
                    *sample = *value;
                    *value = value.wrapping_add(1);
                }
            })),
        };
        let layout = Layout {
            output: true,
            input: true,
        };
        Self {
            card: Card::new(activation, layout).unwrap(),
            control: Driver::new(mem.clone(), 32),
            tx,
            rx,
            mem,
            audio,
            samples,
            input_frames,
            now: Instant::now(),
        }
    }

    fn step(&mut self, ms: u64) {
        self.now += Duration::from_millis(ms);
        self.card.service(&self.audio, self.now);
    }

    fn output_next(&self) -> Option<Instant> {
        self.card.output.as_ref().unwrap().next
    }

    fn output_state(&self) -> &State {
        &self.card.output.as_ref().unwrap().state
    }

    fn capture_state(&self) -> &State {
        &self.card.input.as_ref().unwrap().state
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

    fn prepare_capture(&mut self) {
        assert_eq!(self.command(&CAPTURE_PARAMS), OK);
        assert_eq!(self.command(&[PREPARE, 1]), OK);
    }

    fn offer(&mut self, len: u32, offset: u64) -> u16 {
        self.tx.offer(&[
            (AUDIO, 4, false),
            (AUDIO + 4, len, false),
            (STATUS + offset, 8, true),
        ])
    }

    /// One capture period: xfer header (stream 1), writable PCM, writable status.
    fn offer_rx(&mut self, len: u32, offset: u64) -> u16 {
        self.mem.write_u32(AUDIO, 1).unwrap();
        self.rx.offer(&[
            (AUDIO, 4, false),
            (CAPTURE_DATA + offset, len, true),
            (CAPTURE_STATUS + offset, 8, true),
        ])
    }
}

#[test]
fn advertises_output_and_capture_and_checks_all_request_fields() {
    let mut g = Guest::new();
    assert_eq!(g.command(&[PCM_INFO, 0, 1, 32]), OK);
    assert_eq!(g.mem.read_u64(RESPONSE + 12).unwrap(), 1 << 5);
    assert_eq!(g.mem.read_u64(RESPONSE + 20).unwrap(), 1 << 7);
    assert_eq!(g.mem.read_u32(RESPONSE + 28).unwrap(), 0x20200);
    assert_eq!(g.command(&[PCM_INFO, 1, 1, 32]), OK);
    assert_eq!(g.mem.read_u32(RESPONSE + 28).unwrap(), 0x20201);
    assert_eq!(g.command(&[PCM_INFO, 2, 1, 32]), BAD_MSG);
    assert_eq!(g.command(&[PCM_INFO, 0, 2, 32]), BAD_MSG);
    assert_eq!(g.command(&[PCM_INFO, 0, 1, 64]), BAD_MSG);
    assert_eq!(g.command(&[0x200]), NOT_SUPP);
    assert_eq!(g.command(&[SET_PARAMS]), BAD_MSG);
    assert_eq!(g.command(&[SET_PARAMS, 0, 0, 0, 0, 0, 0]), BAD_MSG);
    for (field, value, expected) in [
        (1, 2, BAD_MSG),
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
    // The capture stream has its own state machine and stream id.
    assert_eq!(g.command(&[START, 1]), BAD_MSG);
    g.prepare_capture();
    assert_eq!(g.command(&[START, 1]), OK);
    assert_eq!(g.command(&[STOP, 1]), OK);
    assert_eq!(g.command(&[RELEASE, 1]), OK);
}

#[test]
fn paces_a_split_period_and_honors_interrupt_suppression() {
    let mut g = Guest::new();
    g.mem.write_u16(AVAIL, 1).unwrap();
    g.prepare();
    assert_eq!(g.card.interrupt.status(), 0);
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
    assert_eq!(g.card.interrupt.status(), 0);
    g.step(1);
    assert_eq!(g.tx.take_used(), Some((head, 8)));
    assert_eq!(g.mem.read_u64(STATUS).unwrap(), OK as u64);
    assert_ne!(g.card.interrupt.status(), 0);
    assert!(g.output_next().is_none());
    g.step(1000);
    assert_eq!(*g.samples.lock().unwrap(), samples);
    assert_eq!(g.tx.take_used(), None);
    g.card.interrupt.acknowledge(u32::MAX);
    g.mem.write_u16(TX_AVAIL, 1).unwrap();
    let short = g.offer(4, 8);
    g.step(0);
    g.step(1);
    assert_eq!(g.tx.take_used(), Some((short, 8)));
    assert_eq!(g.card.interrupt.status(), 0);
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
fn capture_delivers_paced_periods_to_the_driver() {
    let mut g = Guest::new();
    g.prepare_capture();
    // 1920 bytes is 480 stereo frames of 16-bit PCM: 10 ms at 48 kHz.
    let first = g.offer_rx(1920, 0);
    assert_eq!(g.command(&[START, 1]), OK);
    assert_eq!(g.rx.take_used(), Some((first, 1928)));
    assert_eq!(
        g.mem.read_u32(CAPTURE_STATUS).unwrap(),
        OK,
        "status follows the PCM bytes"
    );
    assert_eq!(*g.input_frames.lock().unwrap(), 480);
    assert_eq!(g.mem.read_u16(CAPTURE_DATA).unwrap(), 0);
    assert_eq!(g.mem.read_u16(CAPTURE_DATA + 1918).unwrap(), 959);
    assert!(g.card.interrupt.status() != 0);
    g.card.interrupt.acknowledge(u32::MAX);

    let second = g.offer_rx(1920, 8);
    g.step(3);
    assert_eq!(g.rx.take_used(), None);
    g.step(7);
    assert_eq!(g.rx.take_used(), Some((second, 1928)));
    assert_eq!(*g.input_frames.lock().unwrap(), 960);
    assert_eq!(g.mem.read_u16(CAPTURE_DATA + 8).unwrap(), 960);
    assert_eq!(g.mem.read_u16(CAPTURE_DATA + 8 + 1918).unwrap(), 1919);

    assert_eq!(g.command(&[STOP, 1]), OK);
    assert!(*g.capture_state() == State::Paused);
    assert_eq!(g.command(&[START, 1]), OK);
    // With no queued RX buffer, the worker waits for the driver's kick.
    g.step(100);
    assert_eq!(*g.input_frames.lock().unwrap(), 960);
    let third = g.offer_rx(1920, 16);
    g.step(0);
    assert_eq!(g.rx.take_used(), Some((third, 1928)));
    assert_eq!(*g.input_frames.lock().unwrap(), 1440);
}

#[test]
fn malformed_capture_buffers_are_returned_with_io_error() {
    let mut g = Guest::new();
    g.prepare_capture();
    // Wrong stream id in the request header.
    let wrong_id = g.rx.offer(&[
        (AUDIO, 4, false),
        (CAPTURE_DATA, 1920, true),
        (CAPTURE_STATUS, 8, true),
    ]);
    g.mem.write_u32(AUDIO, 0).unwrap();
    // Data buffer is one byte too short for the period plus status.
    let short = g.rx.offer(&[
        (AUDIO + 16, 4, false),
        (CAPTURE_DATA + 4096, 1919, true),
        (CAPTURE_STATUS + 4096, 8, true),
    ]);
    g.mem.write_u32(AUDIO + 16, 1).unwrap();
    let good = g.rx.offer(&[
        (AUDIO + 32, 4, false),
        (CAPTURE_DATA + 8192, 1920, true),
        (CAPTURE_STATUS + 8192, 8, true),
    ]);
    g.mem.write_u32(AUDIO + 32, 1).unwrap();
    assert_eq!(g.command(&[START, 1]), OK);
    assert_eq!(g.rx.take_used(), Some((wrong_id, 1928)));
    assert_eq!(g.mem.read_u32(CAPTURE_STATUS).unwrap(), IO_ERR);
    assert_eq!(g.rx.take_used(), Some((short, 0)));
    assert_eq!(g.rx.take_used(), Some((good, 1928)));
    assert_eq!(g.mem.read_u32(CAPTURE_STATUS + 8192).unwrap(), OK);
    assert_eq!(*g.input_frames.lock().unwrap(), 480);
}

#[test]
fn capture_release_retires_queued_buffers_with_silence() {
    let mut g = Guest::new();
    g.prepare_capture();
    let first = g.offer_rx(1920, 0);
    let second = g.offer_rx(1920, 8);
    assert_eq!(g.command(&[RELEASE, 1]), OK);
    for (i, head) in [first, second].iter().enumerate() {
        let offset = i as u64 * 8;
        assert_eq!(g.rx.take_used(), Some((*head, 1928)));
        assert_eq!(g.mem.read_u32(CAPTURE_STATUS + offset).unwrap(), OK);
        assert_eq!(g.mem.read_u16(CAPTURE_DATA + offset).unwrap(), 0);
        assert_eq!(g.mem.read_u16(CAPTURE_DATA + offset + 1918).unwrap(), 0);
    }
    assert_eq!(g.command(&[PREPARE, 1]), OK);
    assert_eq!(g.command(&[START, 1]), OK);
    g.step(100);
    assert_eq!(*g.input_frames.lock().unwrap(), 0);
}

#[test]
fn worker_wakes_and_reset_discards_the_old_rings() {
    let run = Arc::new(RunControl::new());
    let mut device = Sound::new(
        Audio {
            output: Some(Arc::new(|_| {})),
            input: None,
        },
        run.clone(),
    )
    .unwrap();
    assert_eq!(device.device_id(), 25);
    assert_eq!(device.queue_max_sizes().len(), 4);
    let mut config = [0xff; 16];
    device.read_config(0, &mut config);
    assert_eq!(config[4..8], 1u32.to_le_bytes());
    config[4] = 0;
    assert_eq!(config, [0; 16]);
    for _ in 0..2 {
        let mem = memory();
        let (a, mut tx, _rx) = activation(mem.clone());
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
fn sound_requires_at_least_one_stream() {
    let run = Arc::new(RunControl::new());
    assert!(matches!(
        Sound::new(
            Audio {
                output: None,
                input: None,
            },
            run.clone()
        ),
        Err(Error::InvalidArgument(_))
    ));
    let both = Sound::new(
        Audio {
            output: Some(Arc::new(|_| {})),
            input: Some(Arc::new(|_| {})),
        },
        run,
    )
    .unwrap();
    let mut config = [0u8; 16];
    both.read_config(0, &mut config);
    drop(both);
    assert_eq!(config[4..8], 2u32.to_le_bytes());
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
        assert!(*g.output_state() == State::Idle);
        assert!(*g.capture_state() == State::Idle);
    }
}

#[test]
fn reset_waits_for_callback_and_abandons_remaining_audio() {
    let run = Arc::new(RunControl::new());
    let (entered, called) = mpsc::sync_channel(1);
    let (proceed, wait) = mpsc::sync_channel(1);
    let wait = Mutex::new(wait);
    let mut device = Sound::new(
        Audio {
            output: Some(Arc::new(move |_| {
                entered.try_send(()).unwrap();
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            })),
            input: None,
        },
        run,
    )
    .unwrap();

    let mem = memory();
    let (a, mut tx, _rx) = activation(mem.clone());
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
