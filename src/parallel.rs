// SPDX-License-Identifier: MPL-2.0

use crate::{Compression, StreamInfo, frame};
use std::{
    collections::VecDeque,
    io,
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

#[derive(Default)]
pub struct Packet {
    pub samples: Vec<i32>,
    pub bytes: Vec<u8>,
}

impl Packet {
    fn encode(&mut self, info: StreamInfo, level: Compression) {
        frame::encode(info, &self.samples, level).finish(&mut self.bytes);
    }
}

struct Worker {
    input: Sender<Packet>,
    output: Receiver<Packet>,
    handle: JoinHandle<()>,
}

impl Worker {
    fn start(info: StreamInfo, level: Compression) -> io::Result<Self> {
        let (input, jobs) = mpsc::channel::<Packet>();
        let (done, output) = mpsc::channel();
        let handle = thread::Builder::new().spawn(move || {
            for mut packet in jobs {
                packet.encode(info, level);
                if done.send(packet).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            input,
            output,
            handle,
        })
    }

    fn stop(self) {
        drop(self.input);
        let _ = self.handle.join();
    }
}

fn stopped<T>(_: T) -> io::Error {
    io::Error::other("TAK encoder worker stopped")
}

// Each worker has exactly one outstanding frame. Queue order is stream
// order, regardless of how long individual frames take to compress.
#[derive(Default)]
pub struct Queue(VecDeque<Worker>);

impl Queue {
    // On success, true means the packet now contains the oldest encoded
    // frame. Otherwise it is an empty buffer for the next PCM samples.
    pub fn submit(
        &mut self,
        packet: &mut Packet,
        info: StreamInfo,
        level: Compression,
        threads: u8,
    ) -> io::Result<bool> {
        if threads == 1 {
            packet.encode(info, level);
            return Ok(true);
        }
        let full = self.0.len() == usize::from(threads);
        if full {
            self.0.rotate_left(1);
        } else {
            self.0.push_back(Worker::start(info, level)?);
        }
        let worker = self.0.back().unwrap();
        let ready = if full {
            worker.output.recv().map_err(stopped)?
        } else {
            Packet::default()
        };
        worker
            .input
            .send(std::mem::replace(packet, ready))
            .map_err(stopped)?;
        Ok(full)
    }

    pub fn next(&mut self) -> io::Result<Option<Packet>> {
        let Some(worker) = self.0.pop_front() else {
            return Ok(None);
        };
        let ready = worker.output.recv();
        worker.stop();
        ready.map(Some).map_err(stopped)
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        for worker in self.0.drain(..) {
            worker.stop();
        }
    }
}
