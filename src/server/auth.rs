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

use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};

pub(crate) struct VncAuth {
    cipher: Des,
}

impl VncAuth {
    pub fn new(password: &str) -> Self {
        let mut key = [0; 8];
        for (target, source) in key.iter_mut().zip(password.bytes()) {
            *target = source.reverse_bits();
        }
        Self {
            cipher: Des::new(&key.into()),
        }
    }

    pub fn challenge() -> [u8; 16] {
        rand::random()
    }

    pub fn verify(&self, response: &[u8; 16], challenge: &[u8; 16]) -> bool {
        let mut expected = *challenge;
        for chunk in expected.as_chunks_mut::<8>().0 {
            self.cipher.encrypt_block(chunk.into());
        }
        response
            .iter()
            .zip(expected)
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_a_known_vnc_response_and_truncates_the_password() {
        let challenge = std::array::from_fn(|index| index as u8);
        let expected = [
            0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
            0x38, 0xe2,
        ];
        let auth = VncAuth::new("password");
        assert!(auth.verify(&expected, &challenge));
        assert!(VncAuth::new("password-extra").verify(&expected, &challenge));
        assert!(!VncAuth::new("wrong").verify(&expected, &challenge));
        for index in 0..expected.len() {
            let mut changed = expected;
            changed[index] ^= 1;
            assert!(!auth.verify(&changed, &challenge));
        }
    }
}
