use std::process::Command;

#[path = "../../xcmd-compressed/tests/common/mod.rs"]
mod common;

const EXTENSION: &str = "zst";
const ALTERNATE: &str = "tzst";
const PREFIX: &[u8] = b"\x28\xb5\x2f\xfd";
const OTHER_EXTENSION: &str = "xz";
const OTHER_PREFIX: &[u8] = b"\xfd7zXZ\0";

fn command(name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zst"));
    command.env("XCMD_CONTAINER_NAME", name);
    command
}

fn encode(bytes: &[u8]) -> Vec<u8> {
    zstd::encode_all(bytes, 3).unwrap()
}

fn decode(bytes: &[u8]) -> Vec<u8> {
    zstd::decode_all(bytes).unwrap()
}

#[test]
fn frames_and_skippable_frames_read_as_one_file() {
    let mut bytes = encode(b"one");
    // A skippable frame (magic 0x184D2A50, 4 bytes of length, its data).
    bytes.extend([0x50, 0x2a, 0x4d, 0x18, 2, 0, 0, 0, b'x', b'y']);
    bytes.extend(encode(b"two"));
    let host = common::start("file.zst", &bytes);
    assert_eq!(common::read(&host, "/file"), b"onetwo");
}

#[test]
fn a_stream_with_a_long_window_reads() {
    let data: Vec<u8> = (0..200_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    encoder.long_distance_matching(true).unwrap();
    encoder.window_log(28).unwrap();
    std::io::Write::write_all(&mut encoder, &data).unwrap();
    let host = common::start("big.zst", &encoder.finish().unwrap());
    assert_eq!(common::read(&host, "/big"), data);
}
