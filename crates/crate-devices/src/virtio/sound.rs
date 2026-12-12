// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Virtio sound, one message-based playback stream. There are no inputs,
//! jacks, shared memory or events. The guest mixes and resamples to stereo
//! signed 16-bit PCM at 48 kHz. A worker owns the rings and the sample clock:
//! a TX completion tells ALSA that a period has elapsed.

use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate_core::run::RunControl;
use crate_core::{Error, Result, warn};

use super::queue::Chain;
use super::{Activation, F_VERSION_1, Interrupt, Queue, VirtioDevice, read_config_bytes};

pub const ID_SOUND: u32 = 25;
/// Interleaved left/right samples, on the device worker. Return promptly.
pub type Output = Arc<dyn Fn(&[i16]) + Send + Sync>;

const CONTROL_SIZE: u16 = 64;
const TX_SIZE: u16 = 256;
const PCM_INFO: u32 = 0x100;
const SET_PARAMS: u32 = 0x101;
const PREPARE: u32 = 0x102;
const RELEASE: u32 = 0x103;
const START: u32 = 0x104;
const STOP: u32 = 0x105;
const OK: u32 = 0x8000;
const BAD_MSG: u32 = 0x8001;
const NOT_SUPP: u32 = 0x8002;
const IO_ERR: u32 = 0x8003;
const S16: u8 = 5;
const HZ_48000: u8 = 7;
const MAX_BUFFER: u32 = 65536;
const CHUNK_FRAMES: usize = 240; // 5 ms

enum Work {
    Activate(Activation),
    Kick,
    Reset,
    Exit,
}

pub struct Sound {
    work: mpsc::SyncSender<Work>,
    reset_done: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Sound {
    pub fn new(output: Output, run: Arc<RunControl>) -> Result<Self> {
        // One pending kick suffices: a wake checks both queues. The stop
        // hook also wakes an idle worker without waiting for it.
        let (work, inbox) = mpsc::sync_channel(1);
        let (ack, reset_done) = mpsc::sync_channel(0);
        let wake = work.clone();
        run.on_stop(move || {
            let _ = wake.try_send(Work::Kick);
        });
        let thread = thread::Builder::new()
            .name("crate-sound".into())
            .spawn(move || {
                let mut active: Option<Stream> = None;
                while !run.is_stopped() {
                    let next = active.as_ref().and_then(|s| s.next);
                    let work = match next {
                        None => inbox.recv().ok(),
                        Some(t) => {
                            match inbox.recv_timeout(t.saturating_duration_since(Instant::now())) {
                                Ok(work) => Some(work),
                                Err(mpsc::RecvTimeoutError::Timeout) => Some(Work::Kick),
                                Err(mpsc::RecvTimeoutError::Disconnected) => None,
                            }
                        }
                    };
                    match work {
                        Some(Work::Activate(a)) => active = Stream::new(a),
                        Some(Work::Kick) => {}
                        Some(Work::Reset) => {
                            active = None;
                            let _ = ack.send(());
                        }
                        Some(Work::Exit) | None => break,
                    }
                    if run.is_stopped() {
                        break;
                    }
                    if let Some(stream) = &mut active {
                        stream.service(&output, Instant::now());
                    }
                }
            })
            .map_err(|e| Error::NoMemory(format!("the sound thread: {e}")))?;
        Ok(Self {
            work,
            reset_done,
            thread: Some(thread),
        })
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        let _ = self.work.send(Work::Exit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl VirtioDevice for Sound {
    fn device_id(&self) -> u32 {
        ID_SOUND
    }

    fn features(&self) -> u64 {
        F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        // Control, events, playback and capture. Linux probes all four.
        &[CONTROL_SIZE, 16, TX_SIZE, 16]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0; 16];
        config[4] = 1; // streams
        read_config_bytes(&config, offset, data);
    }

    fn activate(&mut self, activation: Activation) {
        let _ = self.work.send(Work::Activate(activation));
    }

    fn notify(&mut self, index: u16) {
        if index == 0 || index == 2 {
            let _ = self.work.try_send(Work::Kick);
        }
    }

    fn reset(&mut self) {
        // The guest may overwrite all descriptors when this returns.
        if self.work.send(Work::Reset).is_ok() {
            let _ = self.reset_done.recv();
        }
    }
}

#[derive(PartialEq, Eq)]
enum State {
    Idle,
    Configured,
    Prepared,
    Playing,
    Paused,
}

struct Period {
    chain: Chain,
    samples: Vec<i16>,
    sent: usize,
}

struct Stream {
    control: Queue,
    tx: Queue,
    interrupt: Arc<Interrupt>,
    state: State,
    period_bytes: u32,
    current: Option<Period>,
    next: Option<Instant>,
}

impl Stream {
    fn new(a: Activation) -> Option<Self> {
        let mut queues = a.queues.into_iter();
        Some(Self {
            control: queues.next()?,
            tx: queues.nth(1)?,
            interrupt: a.interrupt,
            state: State::Idle,
            period_bytes: 0,
            current: None,
            next: None,
        })
    }

    fn service(&mut self, output: &Output, now: Instant) {
        // Bound each pass even if a driver continually refills the ring.
        let mut irq = false;
        for _ in 0..CONTROL_SIZE {
            let Some(chain) = pop(&mut self.control) else {
                break;
            };
            irq |= self.control_request(chain);
        }
        if self.state == State::Playing {
            irq |= self.play(output, now);
        }
        if irq {
            self.interrupt.signal_used();
        }
    }

    fn control_request(&mut self, chain: Chain) -> bool {
        let capacity = chain.writable_len();
        let bad = |q: &mut Queue, chain| finish(q, chain, &BAD_MSG.to_le_bytes());
        if capacity < 4 || !(4..=24).contains(&chain.readable_len()) {
            return bad(&mut self.control, chain);
        }
        let Ok(data) = chain.read_all(self.control.memory(), 24) else {
            return bad(&mut self.control, chain);
        };
        let Some(header) = data.first_chunk::<4>() else {
            return bad(&mut self.control, chain);
        };
        let code = u32::from_le_bytes(*header);
        if code == PCM_INFO {
            // start_id = 0, count = 1, size = sizeof(virtio_snd_pcm_info)
            if data.len() != 16
                || word(&data, 4) != 0
                || word(&data, 8) != 1
                || word(&data, 12) != 32
                || capacity < 36
            {
                return bad(&mut self.control, chain);
            }
            // Status, then node 0, no features, one format and rate, direction output.
            let mut reply = [0; 36];
            reply[..4].copy_from_slice(&OK.to_le_bytes());
            reply[12..20].copy_from_slice(&(1u64 << S16).to_le_bytes());
            reply[20..28].copy_from_slice(&(1u64 << HZ_48000).to_le_bytes());
            reply[29..31].copy_from_slice(&[2, 2]);
            return finish(&mut self.control, chain, &reply);
        }
        let mut irq = false;
        let status = self.command(code, &data, &mut irq);
        irq | finish(&mut self.control, chain, &status.to_le_bytes())
    }

    fn command(&mut self, code: u32, data: &[u8], irq: &mut bool) -> u32 {
        if !(SET_PARAMS..=STOP).contains(&code) {
            return NOT_SUPP;
        }
        let expected = if code == SET_PARAMS { 24 } else { 8 };
        if data.len() != expected || word(data, 4) != 0 {
            return BAD_MSG;
        }
        use State::*;
        match (code, &self.state) {
            (SET_PARAMS, Idle | Configured | Prepared) => {
                let (buffer, period) = (word(data, 8), word(data, 12));
                if period == 0
                    || period % 4 != 0
                    || buffer == 0
                    || buffer % period != 0
                    || data[23] != 0
                {
                    return BAD_MSG;
                }
                if buffer > MAX_BUFFER || word(data, 16) != 0 || data[20..23] != [2, S16, HZ_48000]
                {
                    return NOT_SUPP;
                }
                if self.state == Prepared {
                    *irq |= self.release();
                }
                self.period_bytes = period;
                self.state = Configured;
            }
            (PREPARE, Configured | Prepared) => self.state = Prepared,
            (START, Prepared | Paused) => self.state = Playing,
            (STOP, Playing) => {
                self.next = None;
                self.state = Paused;
            }
            (RELEASE, Prepared | Paused) => {
                *irq |= self.release();
                self.state = Configured;
            }
            _ => return BAD_MSG,
        }
        OK
    }

    /// Retire even unnotified, prebuffered TX before acknowledging RELEASE.
    fn release(&mut self) -> bool {
        let mut irq = false;
        if let Some(period) = self.current.take() {
            irq |= finish_tx(&mut self.tx, period.chain, OK);
        }
        for _ in 0..TX_SIZE {
            let Some(chain) = pop(&mut self.tx) else {
                break;
            };
            irq |= finish_tx(&mut self.tx, chain, OK);
        }
        irq
    }

    /// Only copy the current period. Leave the guest's other periods in
    /// the ring until needed. STOP pauses playback without discarding them.
    fn samples(&self, chain: &Chain) -> Option<Vec<i16>> {
        let size = chain.readable_len();
        if size < 8
            || size > 4 + u64::from(self.period_bytes)
            || size % 4 != 0
            || chain.writable_len() < 8
        {
            return None;
        }
        let data = chain.read_all(self.tx.memory(), size as usize).ok()?;
        if data.len() != size as usize || data[..4] != [0; 4] {
            return None;
        }
        Some(
            data[4..]
                .chunks_exact(2)
                .map(|s| i16::from_le_bytes([s[0], s[1]]))
                .collect(),
        )
    }

    fn play(&mut self, output: &Output, now: Instant) -> bool {
        if self.next.is_some_and(|deadline| now < deadline) {
            return false;
        }
        let mut deadline = self.next.take().unwrap_or(now);
        let mut irq = false;
        if self
            .current
            .as_ref()
            .is_some_and(|p| p.sent == p.samples.len())
        {
            let period = self.current.take().unwrap();
            irq |= finish_tx(&mut self.tx, period.chain, OK);
        }
        if self.current.is_none() {
            for _ in 0..TX_SIZE {
                let Some(chain) = pop(&mut self.tx) else {
                    break;
                };
                if let Some(samples) = self.samples(&chain) {
                    self.current = Some(Period {
                        chain,
                        samples,
                        sent: 0,
                    });
                    break;
                }
                irq |= finish_tx(&mut self.tx, chain, IO_ERR);
            }
        }
        if let Some(p) = &mut self.current {
            let chunk = &p.samples[p.sent..(p.sent + 2 * CHUNK_FRAMES).min(p.samples.len())];
            output(chunk);
            p.sent += chunk.len();
            // Accumulate elapsed sample time, never callback time. After a
            // stall, resume from now rather than delivering a burst.
            if now.duration_since(deadline) >= Duration::from_millis(5) {
                deadline = now;
            }
            self.next =
                Some(deadline + Duration::from_secs_f64((chunk.len() / 2) as f64 / 48000.0));
        }
        irq
    }
}

// The caller checks the request's exact size before decoding its fields.
fn word(data: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(data[i..i + 4].try_into().unwrap())
}

fn pop(queue: &mut Queue) -> Option<Chain> {
    match queue.pop() {
        Ok(chain) => chain,
        Err(e) => {
            warn!("virtio-snd: {e}");
            None
        }
    }
}

fn finish(queue: &mut Queue, chain: Chain, reply: &[u8]) -> bool {
    let len = if chain.writable_len() >= reply.len() as u64 {
        chain.write_all(queue.memory(), reply).unwrap_or(0)
    } else {
        0
    };
    queue.add_used(chain.head, len as u32).is_ok() && queue.needs_interrupt()
}

fn finish_tx(queue: &mut Queue, chain: Chain, result: u32) -> bool {
    // There is no device-side backlog after a period has elapsed.
    let mut reply = [0; 8];
    reply[..4].copy_from_slice(&result.to_le_bytes());
    finish(queue, chain, &reply)
}

#[cfg(test)]
mod tests;
