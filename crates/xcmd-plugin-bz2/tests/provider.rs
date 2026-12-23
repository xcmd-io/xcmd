use std::io::{Read, Write};
use std::process::Command;

use bzip2::{read::MultiBzDecoder, write::BzEncoder, Compression};

#[path = "../../xcmd-compressed/tests/common/mod.rs"]
mod common;

const EXTENSION: &str = "bz2";
const ALTERNATE: &str = "tbz2";
const PREFIX: &[u8] = b"BZh91AY&SY";
const OTHER_EXTENSION: &str = "gz";
const OTHER_PREFIX: &[u8] = b"\x1f\x8b";

fn command(name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-bz2"));
    command.env("XCMD_CONTAINER_NAME", name);
    command
}

fn encode(bytes: &[u8]) -> Vec<u8> {
    let mut writer = BzEncoder::new(Vec::new(), Compression::new(6));
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

fn decode(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    MultiBzDecoder::new(bytes).read_to_end(&mut output).unwrap();
    output
}

#[test]
fn concatenated_streams_read_as_one_file() {
    let mut bytes = encode(b"one");
    bytes.extend(encode(b"two"));
    let host = common::start("file.bz2", &bytes);
    assert_eq!(common::read(&host, "/file"), b"onetwo");
}
