// Copyright 2025 Dustin McAfee
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use bytes::BytesMut;
use flate2::{Compress, Compression, FlushCompress};
use std::io;

pub(crate) struct ZlibStream {
    compressor: Compress,
}

impl ZlibStream {
    pub fn new(level: u8) -> Self {
        Self {
            compressor: Compress::new(Compression::new(u32::from(level)), true),
        }
    }

    pub fn write(&mut self, input: &[u8], output: &mut BytesMut) -> io::Result<()> {
        let base = output.len();
        let before_in = self.compressor.total_in();
        let before_out = self.compressor.total_out();
        let mut consumed = 0;
        let mut produced = 0;
        let mut capacity = input.len() + input.len() / 1000 + 64;
        loop {
            output.resize(base + capacity, 0);
            self.compressor.compress(
                &input[consumed..],
                &mut output[base + produced..],
                FlushCompress::Sync,
            )?;
            let next_in = (self.compressor.total_in() - before_in) as usize;
            let next_out = (self.compressor.total_out() - before_out) as usize;
            if next_in == input.len() && next_out < capacity {
                output.truncate(base + next_out);
                return Ok(());
            }
            if (next_in, next_out) == (consumed, produced) {
                return Err(io::Error::other("compression made no progress"));
            }
            consumed = next_in;
            produced = next_out;
            capacity = capacity
                .checked_mul(2)
                .ok_or_else(|| io::Error::other("compressed data too large"))?;
        }
    }

    pub fn write_block(&mut self, input: &[u8], output: &mut BytesMut) -> io::Result<()> {
        let header = output.len();
        output.extend_from_slice(&[0; 4]);
        self.write(input, output)?;
        let len = u32::try_from(output.len() - header - 4)
            .map_err(|_| io::Error::other("compressed block too large"))?;
        output[header..header + 4].copy_from_slice(&len.to_be_bytes());
        Ok(())
    }
}
