use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) struct VncAuth {
    cipher: Des,
}

impl VncAuth {
    pub(super) fn new(password: &str) -> Self {
        let mut key = [0; 8];
        for (target, source) in key.iter_mut().zip(password.bytes()) {
            *target = source.reverse_bits();
        }
        Self {
            cipher: Des::new(&key.into()),
        }
    }

    pub(super) async fn authenticate(
        &self,
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> io::Result<bool> {
        let mut expected = [0; 16];
        getrandom::fill(&mut expected)?;
        stream.write_all(&expected).await?;
        for chunk in expected.as_chunks_mut::<8>().0 {
            self.cipher.encrypt_block(chunk.into());
        }
        let mut response = [0; 16];
        stream.read_exact(&mut response).await?;
        let difference = response
            .iter()
            .zip(expected)
            .fold(0, |diff, (a, b)| diff | (a ^ b));
        Ok(difference == 0)
    }
}
