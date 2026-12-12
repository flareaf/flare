//! Supply the pinned SQLCipher sources to Cargo (docs/guidelines/app.md F5;
//! docs/guidelines/envelopes.md E2). Only the iOS App Group build uses the
//! local POSIX VFS without probing for external filesystem types.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub use sqlcipher_upstream::{
    HEADER_FILE, LIBTOMCRYPT_INCLUDE_DIR, LIBTOMCRYPT_SOURCES, LIBTOMCRYPT_VERSION, SOURCE_FILE,
    SQLCIPHER_VERSION, SQLITE_VERSION,
};

const APPLE_GUARD: &str = "#if defined(__APPLE__) || SQLITE_ENABLE_LOCKING_STYLE\n";
const DECLARATION: &str = "  struct statfs fsInfo;\n";
const PROBE: &str = "  if( fstatfs(fd, &fsInfo) == -1 ){\n";
const LOCAL_GUARD: &[u8] = b"#if !defined(FLARE_SQLCIPHER_LOCAL_IOS) && (defined(__APPLE__) || SQLITE_ENABLE_LOCKING_STYLE)\n";
const LOCAL_CONFIG: &[u8] = b"#define FLARE_SQLCIPHER_LOCAL_IOS 1\n#undef SQLITE_ENABLE_LOCKING_STYLE\n#define SQLITE_ENABLE_LOCKING_STYLE 0\n";

/// On iOS the OS supplies a local App Group directory for all stores. Keep
/// SQLite's default POSIX locks; AFP, network/proxy locking and FAT detection
/// are unnecessary there. Return the upstream source unchanged elsewhere.
pub fn source_dir() -> &'static Path {
    let upstream = sqlcipher_upstream::source_dir();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("ios") {
        return upstream;
    }
    static LOCAL: OnceLock<PathBuf> = OnceLock::new();
    LOCAL.get_or_init(|| match generate_ios_source(upstream) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("prepare the pinned iOS SQLCipher source: {error}");
            std::process::exit(1);
        }
    })
}

fn generate_ios_source(upstream: &Path) -> io::Result<PathBuf> {
    let source = upstream.join(SOURCE_FILE);
    let header = upstream.join(HEADER_FILE);
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-changed={}", header.display());
    let input = fs::read_to_string(&source)?;
    let (before_declaration, after_declaration) = split_guard(&input, DECLARATION)?;
    let (before_probe, after_probe) = split_guard(after_declaration, PROBE)?;

    let out_dir =
        env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("Cargo OUT_DIR is missing"))?;
    let output = PathBuf::from(out_dir).join("flare-sqlcipher-ios");
    fs::create_dir_all(&output)?;
    write_if_changed(
        &output.join(SOURCE_FILE),
        &[
            LOCAL_CONFIG,
            before_declaration.as_bytes(),
            LOCAL_GUARD,
            DECLARATION.as_bytes(),
            before_probe.as_bytes(),
            LOCAL_GUARD,
            PROBE.as_bytes(),
            after_probe.as_bytes(),
        ],
    )?;
    write_if_changed(&output.join(HEADER_FILE), &[&fs::read(header)?])?;
    Ok(output)
}

// Match the declaration and probe independently, not every Apple guard in
// the amalgamation. A changed upstream source must fail closed at build time.
fn split_guard<'a>(source: &'a str, following_line: &str) -> io::Result<(&'a str, &'a str)> {
    let anchor = format!("{APPLE_GUARD}{following_line}");
    let mut matches = source.match_indices(&anchor);
    match (matches.next(), matches.next()) {
        (Some((offset, matched)), None) => {
            Ok((&source[..offset], &source[offset + matched.len()..]))
        }
        _ => Err(io::Error::other(
            "the pinned SQLCipher FAT probe has changed",
        )),
    }
}

fn write_if_changed(path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    match fs::File::open(path) {
        Ok(file) => {
            if same_contents(BufReader::new(file), parts)? {
                return Ok(());
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = fs::File::create(path)?;
    for part in parts {
        file.write_all(part)?;
    }
    Ok(())
}

fn same_contents(mut file: impl BufRead, parts: &[&[u8]]) -> io::Result<bool> {
    for mut part in parts.iter().copied() {
        while !part.is_empty() {
            let buffer = file.fill_buf()?;
            let n = buffer.len().min(part.len());
            if n == 0 || buffer[..n] != part[..n] {
                return Ok(false);
            }
            file.consume(n);
            part = &part[n..];
        }
    }
    Ok(file.fill_buf()?.is_empty())
}
