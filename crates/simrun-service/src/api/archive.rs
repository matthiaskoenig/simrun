//! The output of a task as a tar, streamed while the files are read, as python's
//! `tarfile` writes it in the PAX format: a ustar header per file (a PAX header
//! before it for a name of more than 100 bytes or of other characters than
//! ASCII, and for a size beyond the 11 octal digits of ustar), the content padded
//! to blocks of 512 bytes, two zero blocks and the rest of the last record of
//! 10240 bytes.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

/// A block of a tar.
pub const BLOCKSIZE: u64 = 512;
/// A record of a tar, 20 blocks.
pub const RECORDSIZE: u64 = 20 * BLOCKSIZE;
/// The largest chunk of a file in a streamed tar.
pub const TAR_CHUNK: usize = 1024 * 1024;

/// A string field of a header: the bytes, cut to `length`, padded with NUL.
fn stn(text: &[u8], length: usize) -> Vec<u8> {
    let mut field: Vec<u8> = text.iter().copied().take(length).collect();
    field.resize(length, 0);
    field
}

/// A number field of a header, octal with a NUL, as `tarfile.itn` writes it.
fn itn(value: u64, digits: usize) -> Vec<u8> {
    let mut field = format!("{value:0width$o}", width = digits - 1).into_bytes();
    field.truncate(digits - 1);
    field.push(0);
    field
}

fn header(name: &[u8], mode: u32, size: u64, mtime: u64, kind: u8) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512);
    buf.extend(stn(name, 100));
    buf.extend(itn(u64::from(mode & 0o7777), 8));
    buf.extend(itn(0, 8));
    buf.extend(itn(0, 8));
    buf.extend(itn(size, 12));
    buf.extend(itn(mtime, 12));
    buf.extend(b"        ");
    buf.push(kind);
    buf.extend(stn(b"", 100));
    buf.extend(b"ustar\x0000");
    buf.extend(stn(b"", 32));
    buf.extend(stn(b"", 32));
    // the device numbers of a file which is no device are empty, as python 3.14 writes them
    buf.extend(stn(b"", 8));
    buf.extend(stn(b"", 8));
    buf.extend(stn(b"", 155));
    buf.resize(512, 0);
    let checksum: u32 = buf.iter().map(|b| u32::from(*b)).sum();
    let text = format!("{checksum:06o}\0");
    buf[148..155].copy_from_slice(&text.as_bytes()[..7]);
    buf
}

fn padding(size: u64) -> u64 {
    (BLOCKSIZE - size % BLOCKSIZE) % BLOCKSIZE
}

/// The PAX record of a keyword, its length counting itself.
fn pax_record(keyword: &str, value: &[u8]) -> Vec<u8> {
    let base = keyword.len() + value.len() + 3;
    let mut total = 0;
    loop {
        let next = base + total.to_string().len();
        if next == total {
            break;
        }
        total = next;
    }
    let mut record = format!("{total} {keyword}=").into_bytes();
    record.extend(value);
    record.push(b'\n');
    record
}

/// The headers of a file: a PAX header when ustar cannot hold its name or size,
/// then its ustar header.
pub fn file_headers(name: &str, mode: u32, size: u64, mtime: u64) -> Vec<u8> {
    let mut records = Vec::new();
    if !name.is_ascii() || name.len() > 100 {
        records.extend(pax_record("path", name.as_bytes()));
    }
    let large = size >= 8u64.pow(11);
    if large {
        records.extend(pax_record("size", size.to_string().as_bytes()));
    }
    let mut out = Vec::new();
    if !records.is_empty() {
        out.extend(header(b"././@PaxHeader", 0, records.len() as u64, 0, b'x'));
        let pad = padding(records.len() as u64);
        out.extend(&records);
        out.resize(out.len() + pad as usize, 0);
    }
    let ascii: Vec<u8> = name
        .chars()
        .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
        .collect();
    out.extend(header(
        &ascii,
        mode,
        if large { 0 } else { size },
        mtime,
        b'0',
    ));
    out
}

/// The chunks of a tar of files by their names in it. A file which cannot be
/// opened is left out; one which shrinks while it is read is padded with zeros
/// to the size of its header, one which grows is cut there.
pub fn chunks(files: Vec<(PathBuf, String)>, mut send: impl FnMut(Vec<u8>) -> bool) {
    let mut size: u64 = 0;
    for (path, name) in files {
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        let length = meta.len();
        let mtime = u64::try_from(meta.mtime()).unwrap_or_default();
        let head = file_headers(&name, meta.mode(), length, mtime);
        size += head.len() as u64 + length + padding(length);
        if !send(head) {
            return;
        }
        let mut remaining = length;
        let mut buffer = vec![0u8; TAR_CHUNK];
        while remaining > 0 {
            let want = remaining.min(TAR_CHUNK as u64) as usize;
            let n = file.read(&mut buffer[..want]).unwrap_or(0);
            if n == 0 {
                break;
            }
            remaining -= n as u64;
            if !send(buffer[..n].to_vec()) {
                return;
            }
        }
        let pad = remaining + padding(length);
        if pad > 0 && !send(vec![0u8; pad as usize]) {
            return;
        }
    }
    let end = 2 * BLOCKSIZE;
    let rest = (RECORDSIZE - (size + end) % RECORDSIZE) % RECORDSIZE;
    send(vec![0u8; (end + rest) as usize]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tar_which_the_tar_crate_reads() {
        let dir = tempfile::tempdir().unwrap();
        let long = "d/".to_owned() + &"x".repeat(120);
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("a.txt"), b"alpha").unwrap();
        std::fs::write(dir.path().join(&long), b"long").unwrap();
        let files = vec![
            (dir.path().join("a.txt"), "a.txt".to_owned()),
            (dir.path().join("missing"), "missing".to_owned()),
            (dir.path().join(&long), long.clone()),
        ];
        let mut out = Vec::new();
        chunks(files, |c| {
            out.extend(c);
            true
        });
        assert_eq!(out.len() as u64 % RECORDSIZE, 0);
        let mut archive = tar::Archive::new(&out[..]);
        let names: Vec<(String, Vec<u8>)> = archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let mut data = Vec::new();
                e.read_to_end(&mut data).unwrap();
                (e.path().unwrap().to_string_lossy().into_owned(), data)
            })
            .collect();
        assert_eq!(
            names,
            [
                ("a.txt".to_owned(), b"alpha".to_vec()),
                (long, b"long".to_vec())
            ]
        );
    }

    #[test]
    fn the_header_of_python() {
        // tarfile.TarInfo("a.txt"), size 5, mode 0o644, mtime 1700000000, PAX_FORMAT
        let head = file_headers("a.txt", 0o100_644, 5, 1_700_000_000);
        assert_eq!(head.len(), 512);
        assert_eq!(&head[100..108], b"0000644\0");
        assert_eq!(&head[124..136], b"00000000005\0");
        assert_eq!(&head[257..265], b"ustar\x0000");
        assert_eq!(&head[148..156], b"006763\0 ");
        // a long name, the PAX header before the ustar header
        let long = file_headers(&format!("d/{}", "x".repeat(120)), 0o644, 4, 1);
        let hex: String = long.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, PYTHON_LONG);
    }

    const PYTHON_LONG: &str = "2e2f2e2f4050617848656164657200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003030303030303000303030303030300030303030303030003030303030303030323034003030303030303030303030003031303231310020780000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000075737461720030300000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000031333220706174683d642f7878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878780a0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000642f787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787878787830303030363434003030303030303000303030303030300030303030303030303030340030303030303030303030310030333531343500203000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000757374617200303000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
}
