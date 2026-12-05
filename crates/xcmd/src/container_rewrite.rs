use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tempfile::NamedTempFile;
use xcmd_core::host::{PluginHost, Replies};
use xcmd_protocol::{
    code, op, ContainerChange, ContainerOptions, Request, Response, MAX_READ_BYTES,
    MAX_WRITE_BYTES,
};

fn plugin_error(code: Option<String>, message: String) -> io::Error {
    let kind = match code.as_deref() {
        Some(code::CANCELLED) => io::ErrorKind::Interrupted,
        Some(code::NOT_FOUND) => io::ErrorKind::NotFound,
        Some(code::ACCESS_DENIED) => io::ErrorKind::PermissionDenied,
        Some(code::EXISTS) => io::ErrorKind::AlreadyExists,
        Some(code::INVALID_PATH) => io::ErrorKind::InvalidInput,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, message)
}

fn receive(
    replies: &mut Replies,
    cancelled: &AtomicBool,
    timeout: Duration,
) -> io::Result<Response> {
    let mut deadline = Instant::now() + timeout;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Container edit cancelled",
            ));
        }
        replies.extend_deadline_for_form(&mut deadline, timeout);
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Container provider timed out",
            ));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Progress { .. }) => deadline = Instant::now() + timeout,
            Ok(response) => return Ok(response),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("Container provider stopped"))
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn ready(replies: &mut Replies, cancelled: &AtomicBool, expected: Option<u64>) -> io::Result<u64> {
    match receive(replies, cancelled, Duration::from_secs(30 * 60))? {
        Response::WriteReady { offset, .. } if expected.is_none_or(|value| value == offset) => {
            Ok(offset)
        }
        Response::Error { code, message, .. } => Err(plugin_error(code, message)),
        _ => Err(io::Error::other("Unexpected container rewrite response")),
    }
}

fn output_chunk(
    host: &Arc<PluginHost>,
    target: u64,
    offset: u64,
    length: u64,
    size: u64,
    cancelled: &AtomicBool,
) -> io::Result<Vec<u8>> {
    let id = host.next_id();
    let mut replies = host.request(&Request::ContainerRead {
        id,
        target,
        offset,
        length,
    })?;
    let mut bytes = None;
    loop {
        match receive(&mut replies, cancelled, Duration::from_secs(30))? {
            Response::Data {
                size: actual,
                revision,
                data,
                ..
            } if bytes.is_none() => {
                if actual != size
                    || revision != target.to_string()
                    || data.len() > (length as usize).div_ceil(3) * 4
                {
                    return Err(io::Error::other("Invalid container output metadata"));
                }
                let decoded = STANDARD.decode(data).map_err(|error| {
                    io::Error::other(format!("Invalid container output: {error}"))
                })?;
                if decoded.len() as u64 != length {
                    return Err(io::Error::other("Incomplete container output"));
                }
                bytes = Some(decoded);
            }
            Response::Done { .. } => {
                return bytes
                    .ok_or_else(|| io::Error::other("Container provider returned no output"))
            }
            Response::Error { code, message, .. } => return Err(plugin_error(code, message)),
            _ => return Err(io::Error::other("Unexpected container output response")),
        }
    }
}

pub fn rewrite(
    host: &Arc<PluginHost>,
    changes: Vec<ContainerChange>,
    mut inputs: Vec<File>,
    options: ContainerOptions,
    cancelled: &AtomicBool,
) -> io::Result<NamedTempFile> {
    if !host.info.supports(op::CONTAINER_REWRITE) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Container provider cannot rewrite files",
        ));
    }
    let mut sizes = Vec::with_capacity(inputs.len());
    let mut total = 0u64;
    for input in &inputs {
        let size = input.metadata()?.len();
        total = total
            .checked_add(size)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Container inputs are too large",
                )
            })?;
        sizes.push(size);
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Container edit cancelled",
        ));
    }
    let id = host.next_id();
    let mut replies = match host.request(&Request::ContainerBegin {
        id,
        changes,
        inputs: sizes.clone(),
        options,
    }) {
        Ok(replies) => replies,
        Err(error) => {
            let cleanup = host.send(&Request::ContainerAbort { id });
            return Err(io::Error::other(match cleanup {
                Ok(()) => format!("Could not start container rewrite: {error}; staging cleanup was not confirmed"),
                Err(cleanup) => format!("Could not start container rewrite: {error}; could not abort staging: {cleanup}"),
            }));
        }
    };
    let result = (|| -> io::Result<NamedTempFile> {
        ready(&mut replies, cancelled, Some(0))?;
        let mut offset = 0;
        let mut buffer = vec![0; MAX_WRITE_BYTES as usize];
        for (input, size) in inputs.iter_mut().zip(sizes) {
            input.seek(SeekFrom::Start(0))?;
            let mut remaining = size;
            while remaining != 0 {
                let count = remaining.min(MAX_WRITE_BYTES) as usize;
                input.read_exact(&mut buffer[..count])?;
                host.send(&Request::WriteChunk {
                    id,
                    offset,
                    data: STANDARD.encode(&buffer[..count]),
                })?;
                offset += count as u64;
                remaining -= count as u64;
                ready(&mut replies, cancelled, Some(offset))?;
            }
        }
        if offset != total {
            return Err(io::Error::other("Container input length changed"));
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Container edit cancelled",
            ));
        }
        host.send(&Request::ContainerCommit { id })?;
        let size = ready(&mut replies, cancelled, None)?;
        let mut output = NamedTempFile::new()?;
        let mut offset = 0;
        while offset < size {
            let length = (size - offset).min(MAX_READ_BYTES);
            let bytes = output_chunk(host, id, offset, length, size, cancelled)?;
            output.write_all(&bytes)?;
            offset += length;
        }
        output.flush()?;
        Ok(output)
    })();
    let cleanup = (|| -> io::Result<()> {
        host.send(&Request::ContainerAbort { id })?;
        let never_cancelled = AtomicBool::new(false);
        loop {
            match receive(&mut replies, &never_cancelled, Duration::from_secs(30))? {
                Response::Done { .. } | Response::Error { .. } => return Ok(()),
                Response::WriteReady { .. } => {}
                _ => return Err(io::Error::other("Unexpected container cleanup response")),
            }
        }
    })();
    match (result, cleanup) {
        (Ok(output), Ok(())) => Ok(output),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(io::Error::other(format!(
            "Could not release container rewrite: {error}"
        ))),
        (Err(error), Err(cleanup)) => Err(io::Error::new(
            error.kind(),
            format!("{error}; could not release container rewrite: {cleanup}"),
        )),
    }
}
