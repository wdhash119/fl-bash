//! `iconv` — convert text between encodings (PKZIP 2.0 subset).
//!
//! Supported: UTF-8, UTF-16LE/BE, UTF-16, UTF-32LE/BE, UTF-32, UCS-2LE/BE, UCS-2,
//! LATIN1/ISO-8859-1, CP1252, CP437, CP850, ASCII. Everything else is rejected with
//! ``iconv: conversion from `X' is not supported`` and exit 1 — we never guess.
//!
//! GNU-conformance notes (verified against glibc iconv 2.41 on WSL):
//! - Error text: `iconv: illegal input sequence at position N` (N = byte offset of the
//!   offending sequence). Truncated input: `incomplete character or shift sequence at
//!   end of buffer`. Valid prefix is streamed to stdout before the message.
//! - Exit code: glibc 2.41's iconv returns 0 even when it reports an illegal input
//!   sequence or an unsupported conversion (measured on WSL Debian for four error
//!   shapes). We return 1, which is what POSIX and every other coreutils-style tool
//!   do, so scripts can detect the failure; this is the one deliberate difference.
//! - Decoding UTF-16/UTF-32: a leading BOM selects endianness and is consumed.
//! - Decoding UTF-8: a leading UTF-8 BOM is *kept* as U+FEFF.
//! - Encoding to "UTF-16"/"UTF-32" (no explicit endianness): emits a BOM, content LE.
//! - Encoding to "UCS-2": LE, no BOM.
use crate::path;
use crate::shell::Io;
use std::fs;
use std::io::Read;
use std::path::Path;

// ------------------------------------------------------------------ encoding table

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Enc {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf16,
    Utf32Le,
    Utf32Be,
    Utf32,
    Ucs2Le,
    Ucs2Be,
    Ucs2,
    Latin1,
    Cp1252,
    Cp437,
    Cp850,
    Ascii,
}

/// Normalize an encoding name the way GNU does: case-insensitive, `-`/`_`/spaces ignored.
fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// GNU's wording for an encoding it cannot convert with: only the offending
/// side is named, followed by its Try line.
fn unsupported_conversion(io: &Io, side: &str, name: &str) -> i32 {
    io.err(&format!(
        "iconv: conversion {side} `{name}' is not supported\nTry `iconv --help' or `iconv --usage' for more information.\n"
    ));
    1
}

fn lookup_enc(name: &str) -> Option<Enc> {
    Some(match normalize(name).as_str() {
        "UTF8" => Enc::Utf8,
        "UTF16LE" => Enc::Utf16Le,
        "UTF16BE" => Enc::Utf16Be,
        "UTF16" => Enc::Utf16,
        "UTF32LE" => Enc::Utf32Le,
        "UTF32BE" => Enc::Utf32Be,
        "UTF32" => Enc::Utf32,
        "UCS2LE" => Enc::Ucs2Le,
        "UCS2BE" => Enc::Ucs2Be,
        "UCS2" => Enc::Ucs2,
        "LATIN1" | "ISO88591" | "88591" | "L1" => Enc::Latin1,
        "CP1252" | "WINDOWS1252" | "1252" => Enc::Cp1252,
        "CP437" | "437" => Enc::Cp437,
        "CP850" | "850" => Enc::Cp850,
        "ASCII" | "USASCII" | "ANSIX341968" | "ANSIX341986" => Enc::Ascii,
        _ => return None,
    })
}

const SUPPORTED_LIST: &str = "\
UTF-8
UTF-16LE
UTF-16BE
UTF-16
UTF-32LE
UTF-32BE
UTF-32
UCS-2LE
UCS-2BE
UCS-2
LATIN1
ISO-8859-1
CP1252
CP437
CP850
ASCII
";

// ------------------------------------------------------------------ CP1252 / Latin-1

/// CP1252: 0x80..=0x9F high table; `None` = undefined position (GNU errors there).
const CP1252_HIGH: [Option<char>; 32] = [
    Some('\u{20AC}'), None, Some('\u{201A}'), Some('\u{0192}'), Some('\u{201E}'),
    Some('\u{2026}'), Some('\u{2020}'), Some('\u{2021}'), Some('\u{02C6}'), Some('\u{2030}'),
    Some('\u{0160}'), Some('\u{2039}'), Some('\u{0152}'), None, Some('\u{017D}'), None,
    None, Some('\u{2018}'), Some('\u{2019}'), Some('\u{201C}'), Some('\u{201D}'),
    Some('\u{2022}'), Some('\u{2013}'), Some('\u{2014}'), Some('\u{02DC}'), Some('\u{2122}'),
    Some('\u{0161}'), Some('\u{203A}'), Some('\u{0153}'), None, Some('\u{017E}'), Some('\u{0178}'),
];

// ------------------------------------------------------------------ CP437 / CP850

/// CP437 0x80..=0xFF, in byte order. Generated from Python `cp437` codec (verified against
/// GNU iconv on WSL).
const CP437_HIGH: [char; 128] = [
    '\u{00C7}', '\u{00FC}', '\u{00E9}', '\u{00E2}', '\u{00E4}', '\u{00E0}', '\u{00E5}', '\u{00E7}',
    '\u{00EA}', '\u{00EB}', '\u{00E8}', '\u{00EF}', '\u{00EE}', '\u{00EC}', '\u{00C4}', '\u{00C5}',
    '\u{00C9}', '\u{00E6}', '\u{00C6}', '\u{00F4}', '\u{00F6}', '\u{00F2}', '\u{00FB}', '\u{00F9}',
    '\u{00FF}', '\u{00D6}', '\u{00DC}', '\u{00A2}', '\u{00A3}', '\u{00A5}', '\u{20A7}', '\u{0192}',
    '\u{00E1}', '\u{00ED}', '\u{00F3}', '\u{00FA}', '\u{00F1}', '\u{00D1}', '\u{00AA}', '\u{00BA}',
    '\u{00BF}', '\u{2310}', '\u{00AC}', '\u{00BD}', '\u{00BC}', '\u{00A1}', '\u{00AB}', '\u{00BB}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{2561}', '\u{2562}', '\u{2556}',
    '\u{2555}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255D}', '\u{255C}', '\u{255B}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252C}', '\u{251C}', '\u{2500}', '\u{253C}', '\u{255E}', '\u{255F}',
    '\u{255A}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256C}', '\u{2567}',
    '\u{2568}', '\u{2564}', '\u{2565}', '\u{2559}', '\u{2558}', '\u{2552}', '\u{2553}', '\u{256B}',
    '\u{256A}', '\u{2518}', '\u{250C}', '\u{2588}', '\u{2584}', '\u{258C}', '\u{2590}', '\u{2580}',
    '\u{03B1}', '\u{00DF}', '\u{0393}', '\u{03C0}', '\u{03A3}', '\u{03C3}', '\u{00B5}', '\u{03C4}',
    '\u{03A6}', '\u{0398}', '\u{03A9}', '\u{03B4}', '\u{221E}', '\u{03C6}', '\u{03B5}', '\u{2229}',
    '\u{2261}', '\u{00B1}', '\u{2265}', '\u{2264}', '\u{2320}', '\u{2321}', '\u{00F7}', '\u{2248}',
    '\u{00B0}', '\u{2219}', '\u{00B7}', '\u{221A}', '\u{207F}', '\u{00B2}', '\u{25A0}', '\u{00A0}',
];

/// CP850 0x80..=0xFF, in byte order. Generated from Python `cp850` codec (verified against
/// GNU iconv on WSL).
const CP850_HIGH: [char; 128] = [
    '\u{00C7}', '\u{00FC}', '\u{00E9}', '\u{00E2}', '\u{00E4}', '\u{00E0}', '\u{00E5}', '\u{00E7}',
    '\u{00EA}', '\u{00EB}', '\u{00E8}', '\u{00EF}', '\u{00EE}', '\u{00EC}', '\u{00C4}', '\u{00C5}',
    '\u{00C9}', '\u{00E6}', '\u{00C6}', '\u{00F4}', '\u{00F6}', '\u{00F2}', '\u{00FB}', '\u{00F9}',
    '\u{00FF}', '\u{00D6}', '\u{00DC}', '\u{00F8}', '\u{00A3}', '\u{00D8}', '\u{00D7}', '\u{0192}',
    '\u{00E1}', '\u{00ED}', '\u{00F3}', '\u{00FA}', '\u{00F1}', '\u{00D1}', '\u{00AA}', '\u{00BA}',
    '\u{00BF}', '\u{00AE}', '\u{00AC}', '\u{00BD}', '\u{00BC}', '\u{00A1}', '\u{00AB}', '\u{00BB}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{00C1}', '\u{00C2}', '\u{00C0}',
    '\u{00A9}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255D}', '\u{00A2}', '\u{00A5}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252C}', '\u{251C}', '\u{2500}', '\u{253C}', '\u{00E3}', '\u{00C3}',
    '\u{255A}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256C}', '\u{00A4}',
    '\u{00F0}', '\u{00D0}', '\u{00CA}', '\u{00CB}', '\u{00C8}', '\u{0131}', '\u{00CD}', '\u{00CE}',
    '\u{00CF}', '\u{2518}', '\u{250C}', '\u{2588}', '\u{2584}', '\u{00A6}', '\u{00CC}', '\u{2580}',
    '\u{00D3}', '\u{00DF}', '\u{00D4}', '\u{00D2}', '\u{00F5}', '\u{00D5}', '\u{00B5}', '\u{00FE}',
    '\u{00DE}', '\u{00DA}', '\u{00DB}', '\u{00D9}', '\u{00FD}', '\u{00DD}', '\u{00AF}', '\u{00B4}',
    '\u{00AD}', '\u{00B1}', '\u{2017}', '\u{00BE}', '\u{00B6}', '\u{00A7}', '\u{00F7}', '\u{00B8}',
    '\u{00B0}', '\u{00A8}', '\u{00B7}', '\u{00B9}', '\u{00B3}', '\u{00B2}', '\u{25A0}', '\u{00A0}',
];

// ------------------------------------------------------------------ decode

/// Decode raw bytes into Unicode code points paired with the input byte offset where the
/// character started. Always returns the successfully decoded chars, plus an optional error.
/// GNU streams output: the valid prefix before a failure is written before the error is
/// reported, so we must preserve partial results.
fn decode(data: &[u8], enc: Enc, silent: bool) -> (Vec<(char, usize)>, Option<(String, usize)>) {
    let mut chars = Vec::with_capacity(data.len());
    let err = match enc {
        Enc::Utf8 => {
            let mut i = 0;
            while i < data.len() {
                match std::str::from_utf8(&data[i..]) {
                    Ok(s) => {
                        for (off, c) in s.char_indices() {
                            chars.push((c, i + off));
                        }
                        break;
                    }
                    Err(e) => {
                        let valid = e.valid_up_to();
                        if valid > 0 {
                            // SAFETY: from_utf8 succeeded on this prefix.
                            for (off, c) in std::str::from_utf8(&data[i..i + valid]).unwrap().char_indices() {
                                chars.push((c, i + off));
                            }
                        }
                        i += valid;
                        let bad_len = e.error_len().unwrap_or(data.len() - i);
                        if silent {
                            i += bad_len;
                        } else {
                            return (chars, Some((
                                format!("iconv: illegal input sequence at position {}", i),
                                i,
                            )));
                        }
                    }
                }
            }
            None
        }
        Enc::Latin1 => {
            for (i, &b) in data.iter().enumerate() {
                chars.push((b as char, i));
            }
            None
        }
        Enc::Cp1252 => {
            let mut err = None;
            for (i, &b) in data.iter().enumerate() {
                let c = if b < 0x80 {
                    b as char
                } else if b >= 0xA0 {
                    b as char
                } else {
                    match CP1252_HIGH[(b - 0x80) as usize] {
                        Some(c) => c,
                        None => {
                            if silent {
                                continue;
                            }
                            err = Some((
                                format!("iconv: illegal input sequence at position {}", i),
                                i,
                            ));
                            break;
                        }
                    }
                };
                chars.push((c, i));
            }
            err
        }
        Enc::Cp437 | Enc::Cp850 => {
            let table = if enc == Enc::Cp437 { &CP437_HIGH } else { &CP850_HIGH };
            for (i, &b) in data.iter().enumerate() {
                let c = if b < 0x80 { b as char } else { table[(b - 0x80) as usize] };
                chars.push((c, i));
            }
            None
        }
        Enc::Ascii => {
            let mut err = None;
            for (i, &b) in data.iter().enumerate() {
                if b < 0x80 {
                    chars.push((b as char, i));
                } else if silent {
                    continue;
                } else {
                    err = Some((
                        format!("iconv: illegal input sequence at position {}", i),
                        i,
                    ));
                    break;
                }
            }
            err
        }
        Enc::Utf16Le | Enc::Utf16Be | Enc::Utf16 => {
            let (le, data) = strip_utf_bom(data, 2, enc == Enc::Utf16);
            let le = if enc == Enc::Utf16Le { true } else if enc == Enc::Utf16Be { false } else { le };
            let (inner, err) = decode_utf16(data, le);
            chars.extend(inner);
            err
        }
        Enc::Utf32Le | Enc::Utf32Be | Enc::Utf32 => {
            let (le, data) = strip_utf_bom(data, 4, enc == Enc::Utf32);
            let le = if enc == Enc::Utf32Le { true } else if enc == Enc::Utf32Be { false } else { le };
            let (inner, err) = decode_utf32(data, le);
            chars.extend(inner);
            err
        }
        Enc::Ucs2Le | Enc::Ucs2Be | Enc::Ucs2 => {
            let (le, data) = strip_utf_bom(data, 2, enc == Enc::Ucs2);
            let le = if enc == Enc::Ucs2Le { true } else if enc == Enc::Ucs2Be { false } else { le };
            let (inner, err) = decode_utf16(data, le);
            chars.extend(inner);
            err
        }
    };
    (chars, err)
}

/// Strip a BOM if present. Returns (little_endian, remaining_data). `default_le` is used when
/// no BOM is found. For UTF-8 BOM (3 bytes) the BOM is *kept* — caller handles that separately.
fn strip_utf_bom(data: &[u8], unit: usize, default_le: bool) -> (bool, &[u8]) {
    if unit == 2 && data.len() >= 2 {
        if data[0] == 0xFF && data[1] == 0xFE {
            return (true, &data[2..]);
        }
        if data[0] == 0xFE && data[1] == 0xFF {
            return (false, &data[2..]);
        }
    }
    if unit == 4 && data.len() >= 4 {
        if data[0] == 0xFF && data[1] == 0xFE && data[2] == 0x00 && data[3] == 0x00 {
            return (true, &data[4..]);
        }
        if data[0] == 0x00 && data[1] == 0x00 && data[2] == 0xFE && data[3] == 0xFF {
            return (false, &data[4..]);
        }
    }
    (default_le, data)
}

fn decode_utf16(data: &[u8], le: bool) -> (Vec<(char, usize)>, Option<(String, usize)>) {
    // Work with raw u16 code units: Rust `char` cannot hold surrogate code points
    // (D800..DFFF), so we must combine pairs *before* converting to char.
    // Build chars incrementally so a truncated tail preserves the valid prefix.
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut i = 0;
    while i + 1 < data.len() {
        let u = if le {
            u16::from_le_bytes([data[i], data[i + 1]])
        } else {
            u16::from_be_bytes([data[i], data[i + 1]])
        };
        if (0xD800..0xDC00).contains(&u) && i + 3 < data.len() {
            let lo = if le {
                u16::from_le_bytes([data[i + 2], data[i + 3]])
            } else {
                u16::from_be_bytes([data[i + 2], data[i + 3]])
            };
            if (0xDC00..0xE000).contains(&lo) {
                let cp = 0x10000 + ((u as u32 - 0xD800) << 10) + (lo as u32 - 0xDC00);
                match char::from_u32(cp) {
                    Some(c) => out.push((c, i)),
                    None => {
                        return (out, Some((
                            format!("iconv: illegal input sequence at position {}", i),
                            i,
                        )));
                    }
                }
                i += 4;
                continue;
            }
        }
        match char::from_u32(u as u32) {
            Some(c) => out.push((c, i)),
            None => {
                return (out, Some((
                    format!("iconv: illegal input sequence at position {}", i),
                    i,
                )));
            }
        }
        i += 2;
    }
    if i < data.len() {
        return (out, Some((
            "iconv: incomplete character or shift sequence at end of buffer".into(),
            data.len(),
        )));
    }
    (out, None)
}

fn decode_utf32(data: &[u8], le: bool) -> (Vec<(char, usize)>, Option<(String, usize)>) {
    let mut out = Vec::with_capacity(data.len() / 4);
    let mut i = 0;
    while i + 3 < data.len() {
        let u = if le {
            u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]])
        } else {
            u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]])
        };
        match char::from_u32(u) {
            Some(c) => out.push((c, i)),
            None => {
                return (out, Some((
                    format!("iconv: illegal input sequence at position {}", i),
                    i,
                )));
            }
        }
        i += 4;
    }
    if i < data.len() {
        return (out, Some((
            "iconv: incomplete character or shift sequence at end of buffer".into(),
            data.len(),
        )));
    }
    (out, None)
}

// ------------------------------------------------------------------ encode

/// Encode Unicode code points (with their input byte offsets) to bytes. Always returns the
/// bytes encoded so far, plus an optional error. GNU streams output: the valid prefix before a
/// failure is written before the error is reported, so we must preserve partial output.
fn encode(chars: &[(char, usize)], enc: Enc, silent: bool) -> (Vec<u8>, Option<(String, usize)>) {
    let mut out = Vec::with_capacity(chars.len() * 4);
    for &(c, in_off) in chars {
        let cp = c as u32;
        let ok = match enc {
            Enc::Utf8 => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                true
            }
            Enc::Latin1 => {
                if cp <= 0xFF {
                    out.push(cp as u8);
                    true
                } else {
                    false
                }
            }
            Enc::Cp1252 => {
                if cp < 0x80 || (0xA0..=0xFF).contains(&cp) {
                    out.push(cp as u8);
                    true
                } else {
                    // Search the high table.
                    let mut found = None;
                    for (i, &opt) in CP1252_HIGH.iter().enumerate() {
                        if opt == Some(c) {
                            found = Some(0x80 + i as u8);
                            break;
                        }
                    }
                    match found {
                        Some(b) => {
                            out.push(b);
                            true
                        }
                        None => false,
                    }
                }
            }
            Enc::Cp437 | Enc::Cp850 => {
                let table = if enc == Enc::Cp437 { &CP437_HIGH } else { &CP850_HIGH };
                if cp < 0x80 {
                    out.push(cp as u8);
                    true
                } else {
                    let mut found = None;
                    for (i, &tc) in table.iter().enumerate() {
                        if tc == c {
                            found = Some(0x80 + i as u8);
                            break;
                        }
                    }
                    match found {
                        Some(b) => {
                            out.push(b);
                            true
                        }
                        None => false,
                    }
                }
            }
            Enc::Ascii => {
                if cp < 0x80 {
                    out.push(cp as u8);
                    true
                } else {
                    false
                }
            }
            Enc::Utf16Le | Enc::Utf16Be | Enc::Utf16 | Enc::Ucs2Le | Enc::Ucs2Be | Enc::Ucs2 => {
                let le = match enc {
                    Enc::Utf16Be | Enc::Ucs2Be => false,
                    _ => true,
                };
                // UCS-2 is BMP-only: chars above U+FFFF cannot be represented.
                if matches!(enc, Enc::Ucs2Le | Enc::Ucs2Be | Enc::Ucs2) && cp > 0xFFFF {
                    if silent {
                        continue;
                    }
                    return (out, Some((
                        format!("iconv: illegal input sequence at position {}", in_off),
                        in_off,
                    )));
                }
                let units: Vec<u16> = if cp <= 0xFFFF {
                    vec![cp as u16]
                } else {
                    let v = cp - 0x10000;
                    vec![
                        (0xD800 + (v >> 10)) as u16,
                        (0xDC00 + (v & 0x3FF)) as u16,
                    ]
                };
                for u in units {
                    let b = if le { u.to_le_bytes() } else { u.to_be_bytes() };
                    out.extend_from_slice(&b);
                }
                true
            }
            Enc::Utf32Le | Enc::Utf32Be | Enc::Utf32 => {
                let le = enc != Enc::Utf32Be;
                let b = if le { cp.to_le_bytes() } else { cp.to_be_bytes() };
                out.extend_from_slice(&b);
                true
            }
        };
        if !ok {
            if silent {
                continue;
            }
            return (out, Some((
                format!("iconv: illegal input sequence at position {}", in_off),
                in_off,
            )));
        }
    }
    // Prepend BOM for "UTF-16" / "UTF-32" (no explicit endianness). GNU emits a BOM here.
    match enc {
        Enc::Utf16 => {
            let mut bom = vec![0xFF, 0xFE];
            bom.extend_from_slice(&out);
            out = bom;
        }
        Enc::Utf32 => {
            let mut bom = vec![0xFF, 0xFE, 0x00, 0x00];
            bom.extend_from_slice(&out);
            out = bom;
        }
        _ => {}
    }
    (out, None)
}

// ------------------------------------------------------------------ applet

pub fn iconv(args: &[String], io: &Io, cwd: &Path) -> i32 {
    let mut from = Enc::Utf8;
    let mut to = Enc::Utf8;
    let mut silent = false;
    let mut list = false;
    let mut show_version = false;
    let mut show_help = false;
    let mut output: Option<String> = None;
    let mut files: Vec<String> = vec![];

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            files.extend(args[i..].iter().cloned());
            break;
        } else if a.starts_with("--from-code=") {
            match lookup_enc(&a["--from-code=".len()..]) {
                Some(e) => from = e,
                None => {
                    return unsupported_conversion(io, "from", &a["--from-code=".len()..]);
                }
            }
        } else if a.starts_with("--to-code=") {
            match lookup_enc(&a["--to-code=".len()..]) {
                Some(e) => to = e,
                None => {
                    return unsupported_conversion(io, "to", &a["--to-code=".len()..]);
                }
            }
        } else if a == "-f" || a == "--from-code" {
            if i >= args.len() {
                io.err("iconv: option requires an argument\n");
                return 1;
            }
            match lookup_enc(&args[i]) {
                Some(e) => from = e,
                None => {
                    return unsupported_conversion(io, "from", &args[i]);
                }
            }
            i += 1;
        } else if a == "-t" || a == "--to-code" {
            if i >= args.len() {
                io.err("iconv: option requires an argument\n");
                return 1;
            }
            match lookup_enc(&args[i]) {
                Some(e) => to = e,
                None => {
                    return unsupported_conversion(io, "to", &args[i]);
                }
            }
            i += 1;
        } else if a == "-c" {
            silent = true;
        } else if a == "-s" || a == "--silent" {
            silent = true;
        } else if a == "--stdout" || a == "-F" || a == "--force" || a == "--byte-subseq=complete" {
            // Accepted, no-op: we always write to stdout (or -o).
        } else if a == "-l" || a == "--list" {
            list = true;
        } else if a == "-V" || a == "--version" {
            show_version = true;
        } else if a == "-h" || a == "--help" {
            show_help = true;
        } else if a == "-o" {
            if i >= args.len() {
                io.err("iconv: option requires an argument\n");
                return 1;
            }
            output = Some(args[i].clone());
            i += 1;
        } else if a.starts_with('-') && a != "-" {
            io.err(&format!("iconv: invalid option -- '{}'\n", &a[1..2]));
            io.err("Try `iconv --help' or `iconv --usage' for more information.\n");
            // glibc iconv exits 64 for a command-line usage error
            return 64;
        } else {
            files.push(a.clone());
        }
    }

    if show_help {
        io.out("Usage: iconv [OPTION...] [FILE...]\nConvert encoding of given files from one encoding to another.\n");
        return 0;
    }
    if show_version {
        io.out("iconv (flash-sh)\n");
        return 0;
    }
    if list {
        io.out(SUPPORTED_LIST);
        return 0;
    }

    if files.is_empty() {
        files.push("-".into());
    }

    let mut all_out: Vec<u8> = Vec::new();
    let mut conv_err: Option<String> = None;
    for file in &files {
        let mut data = Vec::new();
        if file == "-" {
            if let Some(f) = &io.fds[0] {
                let mut r: &std::fs::File = f;
                if r.read_to_end(&mut data).is_err() {
                    io.err("iconv: cannot read standard input\n");
                    return 1;
                }
            }
        } else {
            let p = path::resolve(cwd, file);
            match fs::File::open(&p).and_then(|mut f| f.read_to_end(&mut data)) {
                Ok(_) => {}
                Err(e) => {
                    io.err(&format!(
                        "iconv: cannot open input file `{}`: {}\n",
                        file,
                        e
                    ));
                    return 1;
                }
            }
        }
        let (chars, decode_err) = decode(&data, from, silent);
        // UTF-8 BOM: GNU keeps it as U+FEFF on decode. We pass it through as a normal char.
        let (bytes, encode_err) = encode(&chars, to, silent);
        all_out.extend_from_slice(&bytes);
        if let Some((msg, _)) = decode_err.or(encode_err) {
            conv_err = Some(msg);
            break;
        }
    }

    // Write whatever we have (GNU streams the valid prefix before an error).
    match &output {
        Some(path) => {
            let p = path::resolve(cwd, path);
            if fs::write(&p, &all_out).is_err() {
                io.err(&format!("iconv: cannot open output file `{}`\n", path));
                return 1;
            }
        }
        None => {
            if !io.write(1, &all_out) {
                return 141;
            }
        }
    }

    if let Some(msg) = conv_err {
        io.err(&format!("{}\n", msg));
        return 1;
    }
    0
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn chars_of(v: &[(char, usize)]) -> Vec<char> {
        v.iter().map(|&(c, _)| c).collect()
    }

    /// Decode and assert no error; returns the (char, offset) pairs.
    fn dec_ok(data: &[u8], enc: Enc) -> Vec<(char, usize)> {
        let (chars, err) = decode(data, enc, false);
        assert!(err.is_none(), "unexpected decode error: {:?}", err);
        chars
    }

    /// Encode and assert no error; returns the bytes.
    fn enc_ok(chars: &[(char, usize)], enc: Enc) -> Vec<u8> {
        let (bytes, err) = encode(chars, enc, false);
        assert!(err.is_none(), "unexpected encode error: {:?}", err);
        bytes
    }

    fn roundtrip(data: &[u8], enc: Enc) -> Vec<u8> {
        let chars = dec_ok(data, enc);
        enc_ok(&chars, enc)
    }

    #[test]
    fn latin1_roundtrip() {
        let data = b"h\xc3\xa9llo";
        assert_eq!(roundtrip(data, Enc::Latin1), data);
    }

    #[test]
    fn cp1252_roundtrip() {
        // 0x93 = left double quote U+201C
        let data = b"\x93quote\x94";
        let chars = dec_ok(data, Enc::Cp1252);
        assert_eq!(chars_of(&chars), vec!['\u{201C}', 'q', 'u', 'o', 't', 'e', '\u{201D}']);
        let back = enc_ok(&chars, Enc::Cp1252);
        assert_eq!(back, data);
    }

    #[test]
    fn cp1252_undefined_byte() {
        let data = b"\x81";
        let (_, err) = decode(data, Enc::Cp1252, false);
        assert!(err.is_some());
        let (chars, err) = decode(data, Enc::Cp1252, true);
        assert!(err.is_none());
        assert!(chars.is_empty());
    }

    #[test]
    fn utf16_le_be() {
        let text = "h\u{e9}llo";
        let utf8 = text.as_bytes().to_vec();
        let chars = dec_ok(&utf8, Enc::Utf8);
        let le = enc_ok(&chars, Enc::Utf16Le);
        let be = enc_ok(&chars, Enc::Utf16Be);
        assert_eq!(chars_of(&dec_ok(&le, Enc::Utf16Le)), chars_of(&chars));
        assert_eq!(chars_of(&dec_ok(&be, Enc::Utf16Be)), chars_of(&chars));
    }

    #[test]
    fn utf16_bom() {
        let text = "hi";
        let chars = dec_ok(text.as_bytes(), Enc::Utf8);
        let with_bom = enc_ok(&chars, Enc::Utf16);
        assert_eq!(&with_bom[..2], &[0xFF, 0xFE]);
        assert_eq!(chars_of(&dec_ok(&with_bom, Enc::Utf16)), chars_of(&chars));
    }

    #[test]
    fn utf8_bom_preserved() {
        let data = b"\xef\xbb\xbfhi";
        let chars = dec_ok(data, Enc::Utf8);
        assert_eq!(chars_of(&chars)[0], '\u{FEFF}');
    }

    #[test]
    fn cp437_spot_check() {
        // spot values taken from glibc iconv 2.41, which matches our table
        // byte-for-byte over the whole 0x80..=0xFF range
        assert_eq!(CP437_HIGH[0], '\u{00C7}'); // 0x80 = Ç
        assert_eq!(CP437_HIGH[0x60], '\u{03B1}'); // 0xE0 = α
        assert_eq!(CP437_HIGH[0x69], '\u{0398}'); // 0xE9 = Θ
    }

    #[test]
    fn cp850_spot_check() {
        assert_eq!(CP850_HIGH[0], '\u{00C7}'); // 0x80 = Ç
        assert_eq!(CP850_HIGH[1], '\u{00FC}'); // 0x81 = ü
    }

    #[test]
    fn silent_skips_invalid() {
        // 0x80 is a defined CP1252 byte (€); 0x81 is one of the five holes, and
        // glibc drops it with -c
        let data = b"x\x81y";
        let chars = decode(data, Enc::Cp1252, true).0;
        assert_eq!(chars_of(&chars), vec!['x', 'y']);
        assert_eq!(chars_of(&decode(b"x\x80y", Enc::Cp1252, true).0), vec!['x', '\u{20ac}', 'y']);
    }

    #[test]
    fn ascii_rejects_high() {
        let data = b"x\xe9";
        let (_, err) = decode(data, Enc::Ascii, false);
        assert!(err.is_some());
        let (chars, err) = decode(data, Enc::Ascii, true);
        assert!(err.is_none());
        assert_eq!(chars_of(&chars), vec!['x']);
    }

    #[test]
    fn utf32_roundtrip() {
        let text = "A\u{1F600}";
        let chars = dec_ok(text.as_bytes(), Enc::Utf8);
        let le = enc_ok(&chars, Enc::Utf32Le);
        assert_eq!(chars_of(&dec_ok(&le, Enc::Utf32Le)), chars_of(&chars));
    }

    #[test]
    fn encode_error_reports_input_offset() {
        // "É ☺": ☺ at input byte offset 3 cannot be encoded to CP437.
        let text = "\u{c9} \u{263a}";
        let chars = dec_ok(text.as_bytes(), Enc::Utf8);
        let (bytes, err) = encode(&chars, Enc::Cp437, false);
        let err = err.expect("expected encode error");
        assert_eq!(err.0, "iconv: illegal input sequence at position 3");
        // Partial output: everything up to the failure is streamed, so "É" (0x90)
        // and the space are emitted before the error is reported.
        assert_eq!(bytes, vec![0x90, 0x20]);
    }

    #[test]
    fn ucs2_rejects_astral() {
        // 😀 (U+1F600) cannot be encoded to UCS-2 (BMP only).
        let text = "\u{1F600}";
        let chars = dec_ok(text.as_bytes(), Enc::Utf8);
        let (_, err) = encode(&chars, Enc::Ucs2Le, false);
        assert!(err.is_some());
    }

    #[test]
    fn decode_error_preserves_partial() {
        // Odd-length UTF-16LE: last byte is truncated.
        let data = [0x68, 0x00, 0x69]; // "h" + half of "i"
        let (chars, err) = decode(&data, Enc::Utf16Le, false);
        assert!(err.is_some());
        assert_eq!(chars_of(&chars), vec!['h']);
    }
}