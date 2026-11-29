//! Authenticated range client for container providers.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const BLOCK: u64 = 256 * 1024;
const MAX_ERROR: usize = 8192;

pub struct RangeSource {
    stream: TcpStream,
    size: u64,
    position: u64,
    cached_at: u64,
    cached: Vec<u8>,
    failed: Option<String>,
}

impl RangeSource {
    pub fn connect(config: &str) -> io::Result<Self> {
        let mut parts = config.split_whitespace();
        if parts.next() != Some("XCMD-RANGE-1") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid container range configuration",
            ));
        }
        let port = parts
            .next()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port != 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Invalid container range port")
            })?;
        let size = parts
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Invalid container range size")
            })?;
        let token = parts
            .next()
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Invalid container range token")
            })?;
        if parts.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid container range configuration",
            ));
        }
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(45)))?;
        stream.set_write_timeout(Some(Duration::from_secs(45)))?;
        stream.write_all(token.as_bytes())?;
        Ok(Self {
            stream,
            size,
            position: 0,
            cached_at: 0,
            cached: Vec::new(),
            failed: None,
        })
    }

    fn fill(&mut self, offset: u64) -> io::Result<()> {
        let start = offset / BLOCK * BLOCK;
        let length = (self.size - start).min(BLOCK) as u32;
        self.stream.write_all(&start.to_le_bytes())?;
        self.stream.write_all(&length.to_le_bytes())?;
        let (header, count) = loop {
            let mut header = [0; 5];
            self.stream.read_exact(&mut header)?;
            let count = u32::from_le_bytes(header[1..].try_into().expect("fixed header")) as usize;
            if header[0] == 2 && count == 0 {
                continue;
            }
            break (header, count);
        };
        if header[0] > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Container range server returned an invalid status",
            ));
        }
        if header[0] == 1 {
            if count > MAX_ERROR {
                return Err(io::Error::other(
                    "Container range server returned an invalid error",
                ));
            }
            let mut message = vec![0; count];
            self.stream.read_exact(&mut message)?;
            return Err(io::Error::other(format!(
                "Container source read failed: {}",
                String::from_utf8_lossy(&message)
            )));
        }
        if count != length as usize {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Container range server returned an incomplete read",
            ));
        }
        let mut data = vec![0; count];
        self.stream.read_exact(&mut data)?;
        self.cached = data;
        self.cached_at = start;
        Ok(())
    }
}

impl Read for RangeSource {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if let Some(error) = &self.failed {
            return Err(io::Error::other(error.clone()));
        }
        if output.is_empty() || self.position >= self.size {
            return Ok(0);
        }
        if self.position < self.cached_at
            || self.position >= self.cached_at + self.cached.len() as u64
        {
            if let Err(error) = self.fill(self.position) {
                self.failed = Some(error.to_string());
                return Err(error);
            }
        }
        let start = (self.position - self.cached_at) as usize;
        let count = output.len().min(self.cached.len() - start);
        output[..count].copy_from_slice(&self.cached[start..start + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for RangeSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(value) => Some(value),
            SeekFrom::Current(value) => self.position.checked_add_signed(value),
            SeekFrom::End(value) => self.size.checked_add_signed(value),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid container seek"))?;
        self.position = position;
        Ok(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn incomplete_transport_data_never_becomes_cached() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut auth_and_request = [0; 76];
            stream.read_exact(&mut auth_and_request).unwrap();
            stream.write_all(&[0, 4, 0, 0, 0, b'a', b'b']).unwrap();
        });
        let mut source =
            RangeSource::connect(&format!("XCMD-RANGE-1 {port} 4 {}", "a".repeat(64))).unwrap();
        assert!(source.read(&mut [0; 4]).is_err());
        assert!(source.read(&mut [0; 4]).is_err());
        worker.join().unwrap();
    }

    #[test]
    fn source_errors_are_reported_on_subsequent_reads() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut auth_and_request = [0; 76];
            stream.read_exact(&mut auth_and_request).unwrap();
            stream.write_all(&[1, 7, 0, 0, 0]).unwrap();
            stream.write_all(b"changed").unwrap();
        });
        let mut source =
            RangeSource::connect(&format!("XCMD-RANGE-1 {port} 4 {}", "a".repeat(64))).unwrap();
        assert!(source
            .read(&mut [0; 4])
            .unwrap_err()
            .to_string()
            .contains("changed"));
        assert!(source
            .read(&mut [0; 4])
            .unwrap_err()
            .to_string()
            .contains("changed"));
        worker.join().unwrap();
    }

    #[test]
    fn progress_frames_do_not_interrupt_range_reads() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut auth_and_request = [0; 76];
            stream.read_exact(&mut auth_and_request).unwrap();
            stream.write_all(&[2, 0, 0, 0, 0]).unwrap();
            stream
                .write_all(&[0, 4, 0, 0, 0, b'd', b'a', b't', b'a'])
                .unwrap();
        });
        let mut source =
            RangeSource::connect(&format!("XCMD-RANGE-1 {port} 4 {}", "a".repeat(64))).unwrap();
        let mut data = [0; 4];
        source.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"data");
        worker.join().unwrap();
    }
}
