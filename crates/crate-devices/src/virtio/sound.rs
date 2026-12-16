// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Virtio sound: one stereo 48 kHz playback stream and, when the host has a
//! microphone, one stereo 48 kHz capture stream. There are no inputs, jacks,
//! shared memory or events. The guest mixes and resamples to stereo signed
//! 16-bit PCM at 48 kHz. A worker owns the rings and the sample clock: a TX
//! completion tells ALSA that a playback period has elapsed, and an RX
//! completion hands ALSA a captured period.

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
/// Interleaved left/right samples, filled on the device worker. Fill every
/// sample; return promptly.
pub type Input = Arc<dyn Fn(&mut [i16]) + Send + Sync>;

/// The streams a sound card has. At least one of them is present.
#[derive(Clone)]
pub struct Audio {
    pub output: Option<Output>,
    pub input: Option<Input>,
}

impl Audio {
    pub fn streams(&self) -> u32 {
        self.output.is_some() as u32 + self.input.is_some() as u32
    }
}

const CONTROL_SIZE: u16 = 64;
const TX_SIZE: u16 = 256;
const RX_SIZE: u16 = 16;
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
    streams: u32,
}

impl Sound {
    pub fn new(audio: Audio, run: Arc<RunControl>) -> Result<Self> {
        let streams = audio.streams();
        if streams == 0 {
            return Err(Error::InvalidArgument(
                "the sound card needs a playback or capture stream".into(),
            ));
        }
        let layout = Layout {
            output: audio.output.is_some(),
            input: audio.input.is_some(),
        };
        // One pending kick suffices: a wake checks every queue. The stop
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
                let mut card: Option<Card> = None;
                while !run.is_stopped() {
                    let next = card.as_ref().and_then(Card::next);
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
                        Some(Work::Activate(a)) => card = Card::new(a, layout),
                        Some(Work::Kick) => {}
                        Some(Work::Reset) => {
                            card = None;
                            let _ = ack.send(());
                        }
                        Some(Work::Exit) | None => break,
                    }
                    if run.is_stopped() {
                        break;
                    }
                    if let Some(card) = &mut card {
                        card.service(&audio, Instant::now());
                    }
                }
            })
            .map_err(|e| Error::NoMemory(format!("the sound thread: {e}")))?;
        Ok(Self {
            work,
            reset_done,
            thread: Some(thread),
            streams,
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
        &[CONTROL_SIZE, 16, TX_SIZE, RX_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0; 16];
        config[4..8].copy_from_slice(&self.streams.to_le_bytes());
        read_config_bytes(&config, offset, data);
    }

    fn activate(&mut self, activation: Activation) {
        let _ = self.work.send(Work::Activate(activation));
    }

    fn notify(&mut self, index: u16) {
        if index == 0 || index == 2 || index == 3 {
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

#[derive(Clone, Copy)]
struct Layout {
    output: bool,
    input: bool,
}

struct Card {
    control: Queue,
    interrupt: Arc<Interrupt>,
    output: Option<Playback>,
    input: Option<Capture>,
}

impl Card {
    fn new(activation: Activation, layout: Layout) -> Option<Self> {
        let mut queues = activation.queues.into_iter();
        let control = queues.next()?;
        let _event = queues.next()?;
        let tx = queues.next()?;
        let rx = if layout.input { queues.next() } else { None };
        if layout.input && rx.is_none() {
            return None;
        }
        let output = layout.output.then(|| Playback::new(tx, 0));
        let input_id = u32::from(layout.output);
        let input = layout.input.then(|| Capture::new(rx.unwrap(), input_id));
        Some(Self {
            control,
            interrupt: activation.interrupt,
            output,
            input,
        })
    }

    /// The earliest playback or capture deadline, if either stream is running.
    fn next(&self) -> Option<Instant> {
        let playback = self.output.as_ref().and_then(|s| s.next);
        let capture = self.input.as_ref().and_then(|s| s.next);
        match (playback, capture) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn service(&mut self, audio: &Audio, now: Instant) {
        // Bound each pass even if a driver continually refills the ring.
        let mut irq = false;
        for _ in 0..CONTROL_SIZE {
            let Some(chain) = pop(&mut self.control) else {
                break;
            };
            irq |= self.control_request(chain);
        }
        if let Some(playback) = &mut self.output {
            if playback.state == State::Playing {
                if let Some(output) = &audio.output {
                    irq |= playback.play(output, now);
                }
            }
        }
        if let Some(capture) = &mut self.input {
            if capture.state == State::Playing {
                if let Some(input) = &audio.input {
                    irq |= capture.capture(input, now);
                }
            }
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
            return self.pcm_info(chain, &data, capacity);
        }
        let mut irq = false;
        let status = self.command(code, &data, &mut irq);
        irq | finish(&mut self.control, chain, &status.to_le_bytes())
    }

    /// Answer PCM_INFO for any range of streams this card has, output first.
    fn pcm_info(&mut self, chain: Chain, data: &[u8], capacity: u64) -> bool {
        let total = u32::from(self.output.is_some()) + u32::from(self.input.is_some());
        if data.len() != 16 || word(data, 12) != 32 {
            return finish(&mut self.control, chain, &BAD_MSG.to_le_bytes());
        }
        let (start, count) = (word(data, 4), word(data, 8));
        if count == 0
            || start > total
            || count > total - start
            || capacity < 4 + 32 * u64::from(count)
        {
            return finish(&mut self.control, chain, &BAD_MSG.to_le_bytes());
        }
        let output_id = self.output.as_ref().map(|s| s.id);
        let input_id = self.input.as_ref().map(|s| s.id);
        let mut reply = vec![0u8; 4 + 32 * count as usize];
        reply[..4].copy_from_slice(&OK.to_le_bytes());
        for i in 0..count {
            let id = start + i;
            let at = 4 + 32 * i as usize;
            reply[at + 8..at + 16].copy_from_slice(&(1u64 << S16).to_le_bytes());
            reply[at + 16..at + 24].copy_from_slice(&(1u64 << HZ_48000).to_le_bytes());
            reply[at + 24] = if Some(id) == output_id {
                0 // output (playback)
            } else if Some(id) == input_id {
                1 // input (capture)
            } else {
                return finish(&mut self.control, chain, &BAD_MSG.to_le_bytes());
            };
            reply[at + 25..at + 27].copy_from_slice(&[2, 2]);
        }
        finish(&mut self.control, chain, &reply)
    }

    fn command(&mut self, code: u32, data: &[u8], irq: &mut bool) -> u32 {
        if !(SET_PARAMS..=STOP).contains(&code) {
            return NOT_SUPP;
        }
        let expected = if code == SET_PARAMS { 24 } else { 8 };
        if data.len() != expected {
            return BAD_MSG;
        }
        let id = word(data, 4);
        if let Some(playback) = &mut self.output {
            if playback.id == id {
                return playback.command(code, data, irq);
            }
        }
        if let Some(capture) = &mut self.input {
            if capture.id == id {
                return capture.command(code, data, irq);
            }
        }
        BAD_MSG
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

/// The fields and checks SET_PARAMS shares between playback and capture.
/// Returns the period in bytes, or the status to answer with.
fn parse_params(data: &[u8]) -> std::result::Result<u32, u32> {
    let (buffer, period) = (word(data, 8), word(data, 12));
    if period == 0 || period % 4 != 0 || buffer == 0 || buffer % period != 0 || data[23] != 0 {
        return Err(BAD_MSG);
    }
    if buffer > MAX_BUFFER || word(data, 16) != 0 || data[20..23] != [2, S16, HZ_48000] {
        return Err(NOT_SUPP);
    }
    Ok(period)
}

struct Period {
    chain: Chain,
    samples: Vec<i16>,
    sent: usize,
}

struct Playback {
    tx: Queue,
    id: u32,
    state: State,
    period_bytes: u32,
    current: Option<Period>,
    next: Option<Instant>,
}

impl Playback {
    fn new(tx: Queue, id: u32) -> Self {
        Self {
            tx,
            id,
            state: State::Idle,
            period_bytes: 0,
            current: None,
            next: None,
        }
    }

    fn command(&mut self, code: u32, data: &[u8], irq: &mut bool) -> u32 {
        if !(SET_PARAMS..=STOP).contains(&code) {
            return NOT_SUPP;
        }
        let expected = if code == SET_PARAMS { 24 } else { 8 };
        if data.len() != expected || word(data, 4) != self.id {
            return BAD_MSG;
        }
        use State::*;
        match (code, &self.state) {
            (SET_PARAMS, Idle | Configured | Prepared) => {
                let period = match parse_params(data) {
                    Ok(period) => period,
                    Err(status) => return status,
                };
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

struct Capture {
    rx: Queue,
    id: u32,
    state: State,
    period_bytes: u32,
    next: Option<Instant>,
}

impl Capture {
    fn new(rx: Queue, id: u32) -> Self {
        Self {
            rx,
            id,
            state: State::Idle,
            period_bytes: 0,
            next: None,
        }
    }

    fn command(&mut self, code: u32, data: &[u8], irq: &mut bool) -> u32 {
        if !(SET_PARAMS..=STOP).contains(&code) {
            return NOT_SUPP;
        }
        let expected = if code == SET_PARAMS { 24 } else { 8 };
        if data.len() != expected || word(data, 4) != self.id {
            return BAD_MSG;
        }
        use State::*;
        match (code, &self.state) {
            (SET_PARAMS, Idle | Configured | Prepared) => {
                let period = match parse_params(data) {
                    Ok(period) => period,
                    Err(status) => return status,
                };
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

    /// Complete every RX period still queued so the driver can reuse its
    /// buffers, with silence, before RELEASE or a new SET_PARAMS.
    fn release(&mut self) -> bool {
        let mut irq = false;
        let zeros = vec![0u8; self.period_bytes as usize];
        for _ in 0..RX_SIZE {
            let Some(chain) = pop(&mut self.rx) else {
                break;
            };
            irq |= complete_rx(&mut self.rx, chain, &zeros, OK, self.period_bytes);
        }
        irq
    }

    fn capture(&mut self, input: &Input, now: Instant) -> bool {
        if self.next.is_some_and(|deadline| now < deadline) {
            return false;
        }
        let mut deadline = self.next.take().unwrap_or(now);
        let period_bytes = self.period_bytes as usize;
        if period_bytes == 0 {
            return false;
        }
        let frames = period_bytes / 4;
        let mut irq = false;
        let mut found: Option<Chain> = None;
        for _ in 0..RX_SIZE {
            let Some(chain) = pop(&mut self.rx) else {
                break;
            };
            let valid_shape =
                chain.readable_len() == 4 && chain.writable_len() >= period_bytes as u64 + 8;
            let right_stream = valid_shape
                && chain
                    .read_all(self.rx.memory(), 4)
                    .is_ok_and(|d| d.len() == 4 && word(&d, 0) == self.id);
            if right_stream {
                found = Some(chain);
                break;
            }
            irq |= fail_rx(&mut self.rx, chain, self.period_bytes);
        }
        let Some(chain) = found else {
            // No buffer to fill: wait for the driver's next kick instead of
            // spinning on a deadline that has already passed.
            self.next = None;
            return irq;
        };
        let mut samples = vec![0i16; frames * 2];
        input(&mut samples);
        let mut pcm = Vec::with_capacity(period_bytes);
        for sample in &samples {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        irq |= complete_rx(&mut self.rx, chain, &pcm, OK, self.period_bytes);
        // Accumulate elapsed sample time, never callback time. After a
        // stall, resume from now rather than delivering a burst.
        if now.duration_since(deadline) >= Duration::from_millis(5) {
            deadline = now;
        }
        self.next = Some(deadline + Duration::from_secs_f64(frames as f64 / 48000.0));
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

/// Write one captured period, then its status, into the driver's buffer.
fn complete_rx(
    queue: &mut Queue,
    chain: Chain,
    pcm: &[u8],
    result: u32,
    period_bytes: u32,
) -> bool {
    if chain.writable_len() < period_bytes as u64 + 8 {
        return queue.add_used(chain.head, 0).is_ok() && queue.needs_interrupt();
    }
    let mut reply = Vec::with_capacity(period_bytes as usize + 8);
    reply.extend_from_slice(&pcm[..period_bytes as usize]);
    reply.extend_from_slice(&result.to_le_bytes());
    reply.extend_from_slice(&0u32.to_le_bytes());
    let len = chain.write_all(queue.memory(), &reply).unwrap_or(0);
    queue.add_used(chain.head, len as u32).is_ok() && queue.needs_interrupt()
}

fn fail_rx(queue: &mut Queue, chain: Chain, period_bytes: u32) -> bool {
    let zeros = vec![0u8; period_bytes as usize];
    complete_rx(queue, chain, &zeros, IO_ERR, period_bytes)
}

#[cfg(test)]
mod tests;
