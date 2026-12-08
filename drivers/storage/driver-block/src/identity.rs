// SPDX-License-Identifier: GPL-2.0-only
use std::fmt::Write;

use scheme_utils::FpathWriter;
use syscall::{
    Error, Result, Stat, ENOENT, ENOTDIR, EROFS, MODE_FILE, O_ACCMODE, O_CREAT, O_DIRECTORY,
    O_RDWR, O_TRUNC, O_WRONLY,
};

pub const IDENTITY_SUFFIX: &str = ".identity";

pub const MAX_BUS_LEN: usize = 16;
pub const MAX_MODEL_LEN: usize = 40;
pub const MAX_SERIAL_LEN: usize = 20;
pub const MAX_FIRMWARE_LEN: usize = 8;
pub const MAX_NAMESPACE_LEN: usize = 10;
pub const MAX_WWN_LEN: usize = 16;
pub const MAX_EUI64_LEN: usize = 16;
pub const MAX_NGUID_LEN: usize = 32;

pub const MAX_ATA_STRING_WORDS: usize = 24;
pub const MAX_HEX_INPUT_BYTES: usize = 16;
pub const MAX_IDENTITY_BYTES: usize = 256;

pub const MAX_IDENTITY_SERIALIZED_BYTES: usize = ("bus=\n".len() + MAX_BUS_LEN)
    + ("model=\n".len() + MAX_MODEL_LEN)
    + ("serial=\n".len() + MAX_SERIAL_LEN)
    + ("firmware=\n".len() + MAX_FIRMWARE_LEN)
    + ("namespace=\n".len() + MAX_NAMESPACE_LEN)
    + ("wwn=\n".len() + MAX_WWN_LEN)
    + ("eui64=\n".len() + MAX_EUI64_LEN)
    + ("nguid=\n".len() + MAX_NGUID_LEN);

const _: () = assert!(MAX_IDENTITY_SERIALIZED_BYTES <= MAX_IDENTITY_BYTES);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DiskIdentity {
    pub bus: String,
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub namespace: Option<u32>,
    pub wwn: String,
    pub eui64: String,
    pub nguid: String,
}

impl DiskIdentity {
    pub fn serialize(&self) -> Vec<u8> {
        let bus = sanitize_ascii(self.bus.as_bytes(), MAX_BUS_LEN);
        let model = sanitize_ascii(self.model.as_bytes(), MAX_MODEL_LEN);
        let serial = sanitize_ascii(self.serial.as_bytes(), MAX_SERIAL_LEN);
        let firmware = sanitize_ascii(self.firmware.as_bytes(), MAX_FIRMWARE_LEN);
        let namespace = match self.namespace {
            Some(nsid) => {
                let formatted = nsid.to_string();
                assert!(formatted.len() <= MAX_NAMESPACE_LEN);
                formatted
            }
            None => String::new(),
        };
        let wwn = sanitize_ascii(self.wwn.as_bytes(), MAX_WWN_LEN);
        let eui64 = sanitize_ascii(self.eui64.as_bytes(), MAX_EUI64_LEN);
        let nguid = sanitize_ascii(self.nguid.as_bytes(), MAX_NGUID_LEN);

        let mut out = String::with_capacity(MAX_IDENTITY_SERIALIZED_BYTES);
        writeln!(out, "bus={bus}").unwrap();
        writeln!(out, "model={model}").unwrap();
        writeln!(out, "serial={serial}").unwrap();
        writeln!(out, "firmware={firmware}").unwrap();
        writeln!(out, "namespace={namespace}").unwrap();
        writeln!(out, "wwn={wwn}").unwrap();
        writeln!(out, "eui64={eui64}").unwrap();
        writeln!(out, "nguid={nguid}").unwrap();

        let bytes = out.into_bytes();
        assert!(bytes.len() <= MAX_IDENTITY_BYTES);
        bytes
    }
}

pub fn sanitize_ascii(raw: &[u8], max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut started = false;
    for &b in raw {
        if !(0x20..=0x7e).contains(&b) {
            continue;
        }
        if !started && b == b' ' {
            continue;
        }
        started = true;
        if out.len() == max_len {
            break;
        }
        out.push(b as char);
    }
    while out.ends_with(' ') {
        out.pop();
    }
    assert!(out.len() <= max_len);
    out
}

pub fn decode_ata_string(words: &[u16], max_len: usize) -> String {
    assert!(words.len() <= MAX_ATA_STRING_WORDS);
    let mut bytes = [0u8; MAX_ATA_STRING_WORDS * 2];
    let mut n = 0;
    for &word in words {
        bytes[n] = (word >> 8) as u8;
        bytes[n + 1] = (word & 0xff) as u8;
        n += 2;
    }
    sanitize_ascii(&bytes[..n], max_len)
}

pub fn format_hex_if_nonzero(bytes: &[u8]) -> String {
    assert!(bytes.len() <= MAX_HEX_INPUT_BYTES);
    if bytes.iter().all(|&b| b == 0) {
        return String::new();
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    assert_eq!(out.len(), bytes.len() * 2);
    out
}

pub fn format_ata_wwn(word87: u16, words108_112: &[u16; 4]) -> String {
    if word87 & (1 << 8) == 0 {
        return String::new();
    }
    let mut raw = [0u8; 8];
    for (i, &word) in words108_112.iter().enumerate() {
        raw[i * 2] = (word >> 8) as u8;
        raw[i * 2 + 1] = (word & 0xff) as u8;
    }
    format_hex_if_nonzero(&raw)
}

pub fn check_identity_open_flags(flags: usize) -> Result<()> {
    if flags & O_DIRECTORY != 0 {
        return Err(Error::new(ENOTDIR));
    }
    let accmode = flags & O_ACCMODE;
    if accmode == O_WRONLY || accmode == O_RDWR || (flags & (O_CREAT | O_TRUNC)) != 0 {
        return Err(Error::new(EROFS));
    }
    Ok(())
}

pub fn open_identity_bytes(
    path_str: &str,
    flags: usize,
    lookup: impl FnOnce(u32) -> Option<DiskIdentity>,
) -> Option<Result<(u32, Vec<u8>)>> {
    let nsid_str = path_str.strip_suffix(IDENTITY_SUFFIX)?;
    if nsid_str.is_empty() || !nsid_str.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Err(Error::new(ENOENT)));
    }
    let nsid = match nsid_str.parse::<u32>() {
        Ok(nsid) => nsid,
        Err(_) => return Some(Err(Error::new(ENOENT))),
    };
    let Some(identity) = lookup(nsid) else {
        return Some(Err(Error::new(ENOENT)));
    };
    if let Err(err) = check_identity_open_flags(flags) {
        return Some(Err(err));
    }
    Some(Ok((nsid, identity.serialize())))
}

pub fn identity_fstat(data: &[u8], stat: &mut Stat) -> Result<()> {
    stat.st_mode = MODE_FILE;
    stat.st_size = data.len() as u64;
    Ok(())
}

pub fn identity_fsize(data: &[u8]) -> u64 {
    data.len() as u64
}

pub fn identity_fpath(scheme_name: &str, nsid: u32, buf: &mut [u8]) -> Result<usize> {
    FpathWriter::with(buf, scheme_name, |w| {
        write!(w, "{nsid}{IDENTITY_SUFFIX}").unwrap();
        Ok(())
    })
}

pub fn identity_read(data: &[u8], buf: &mut [u8], offset: u64) -> Result<usize> {
    let src = usize::try_from(offset)
        .ok()
        .and_then(|o| data.get(o..))
        .unwrap_or(&[]);
    let count = core::cmp::min(src.len(), buf.len());
    buf[..count].copy_from_slice(&src[..count]);
    Ok(count)
}
