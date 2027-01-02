//! The flags of `helion-issue-op-cert`, parsed as Go's `flag` package does:
//! `-x` and `--x`, `-x=v`, a value flag takes the next argument whatever it
//! starts with, and parsing stops at the first non-flag argument or `--`.

use std::fmt::Write as _;

#[derive(Debug, Default)]
pub struct Flags {
    pub operator_cn: String,
    pub ttl_days: i64,
    pub p12_password: String,
    pub p12_password_file: String,
    pub out: String,
    pub insecure_skip_verify: bool,
}

/// Why parsing stopped with the program not to be run.
#[derive(Debug, PartialEq, Eq)]
pub enum FlagError {
    /// `-h` or `-help`: only the usage is printed.
    Help,
    Message(String),
}

/// The usage text, in the layout of Go's `PrintDefaults`.
pub fn usage() -> String {
    // Sorted by name, as Go prints them.
    const FLAGS: [(&str, &str, &str); 6] = [
        (
            "insecure-skip-verify",
            "",
            "Do NOT verify the coordinator's server cert. DEV ONLY.",
        ),
        ("operator-cn", "string", "Operator CommonName. Required."),
        ("out", "string", "Path to write the PKCS#12 file. Required."),
        (
            "p12-password",
            "string",
            "Password protecting the PKCS#12 bundle. Required.",
        ),
        (
            "p12-password-file",
            "string",
            "Read P12 password from this file (newline-trimmed). Overrides --p12-password.",
        ),
        (
            "ttl-days",
            "int",
            "Certificate lifetime in days. Default 90 (coordinator-side).",
        ),
    ];
    let mut out = String::from("Usage of helion-issue-op-cert:\n");
    for (name, kind, description) in FLAGS {
        let space = if kind.is_empty() { "" } else { " " };
        let _ = writeln!(out, "  -{name}{space}{kind}\n    \t{description}");
    }
    out
}

/// Parses `args`. No message ever repeats what follows a `=` of a flag that
/// is not known, which may be a mistyped password flag.
pub fn parse(args: &[&str]) -> Result<Flags, FlagError> {
    let mut flags = Flags::default();
    let mut rest = args.iter();
    while let Some(&arg) = rest.next() {
        let Some(after_dash) = arg.strip_prefix('-').filter(|a| !a.is_empty()) else {
            break;
        };
        if after_dash == "-" {
            break;
        }
        let body = after_dash.strip_prefix('-').unwrap_or(after_dash);
        if body.is_empty() || body.starts_with(['-', '=']) {
            let shown = arg.split('=').next().unwrap_or_default();
            return Err(FlagError::Message(format!("bad flag syntax: {shown}")));
        }
        let (name, attached) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (body, None),
        };
        if name == "insecure-skip-verify" {
            flags.insecure_skip_verify = match attached {
                None => true,
                Some(v) => parse_go_bool(v).ok_or_else(|| {
                    FlagError::Message(format!(
                        "invalid boolean value {v:?} for -{name}: parse error"
                    ))
                })?,
            };
            continue;
        }
        let text = match name {
            "operator-cn" => Some(&mut flags.operator_cn),
            "out" => Some(&mut flags.out),
            "p12-password" => Some(&mut flags.p12_password),
            "p12-password-file" => Some(&mut flags.p12_password_file),
            "ttl-days" => None,
            "help" | "h" => return Err(FlagError::Help),
            _ => {
                return Err(FlagError::Message(format!(
                    "flag provided but not defined: -{name}"
                )))
            }
        };
        let Some(value) = attached.or_else(|| rest.next().copied()) else {
            return Err(FlagError::Message(format!(
                "flag needs an argument: -{name}"
            )));
        };
        match text {
            Some(slot) => *slot = value.to_string(),
            None => {
                flags.ttl_days = parse_go_int(value).map_err(|why| {
                    FlagError::Message(format!("invalid value {value:?} for flag -{name}: {why}"))
                })?
            }
        }
    }
    Ok(flags)
}

fn parse_go_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

const PARSE_ERROR: &str = "parse error";
const OUT_OF_RANGE: &str = "value out of range";

/// Go's `strconv.ParseInt(value, 0, 64)`: a sign, a `0x`, `0o`, `0b` or
/// leading-`0` octal base, and `_` between digits.
fn parse_go_int(value: &str) -> Result<i64, &'static str> {
    let (negative, unsigned) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    if unsigned.is_empty() {
        return Err(PARSE_ERROR);
    }
    let bytes = unsigned.as_bytes();
    let prefixed = |letter: u8| {
        bytes.len() >= 3 && bytes[0] == b'0' && bytes[1].to_ascii_lowercase() == letter
    };
    let (radix, start, has_prefix) = if prefixed(b'b') {
        (2, 2, true)
    } else if prefixed(b'o') {
        (8, 2, true)
    } else if prefixed(b'x') {
        (16, 2, true)
    } else if bytes[0] == b'0' {
        (8, 1, true)
    } else {
        (10, 0, false)
    };

    let limit = i64::MIN.unsigned_abs();
    let mut number: u64 = 0;
    // An underscore may follow a base prefix or a digit, and must be followed
    // by a digit.
    let mut may_underscore = has_prefix;
    let mut after_underscore = false;
    for &byte in &bytes[start..] {
        if byte == b'_' {
            if !may_underscore {
                return Err(PARSE_ERROR);
            }
            may_underscore = false;
            after_underscore = true;
            continue;
        }
        let digit = char::from(byte).to_digit(radix).ok_or(PARSE_ERROR)?;
        number = number
            .checked_mul(u64::from(radix))
            .and_then(|n| n.checked_add(u64::from(digit)))
            .ok_or(OUT_OF_RANGE)?;
        may_underscore = true;
        after_underscore = false;
    }
    if after_underscore {
        return Err(PARSE_ERROR);
    }
    if number > limit || (!negative && number == limit) {
        return Err(OUT_OF_RANGE);
    }
    Ok(if negative {
        0i64.wrapping_sub_unsigned(number)
    } else {
        number as i64
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_int_spellings() {
        for (text, want) in [
            ("0", 0),
            ("90", 90),
            ("+7", 7),
            ("-1", -1),
            ("0x1e", 30),
            ("0X1E", 30),
            ("0o17", 15),
            ("0b101", 5),
            ("017", 15),
            ("1_000", 1000),
            ("0x_1e", 30),
            ("0_17", 15),
            ("-9223372036854775808", i64::MIN),
            ("9223372036854775807", i64::MAX),
        ] {
            assert_eq!(parse_go_int(text), Ok(want), "{text}");
        }
        for text in ["", "-", "x", "1.5", "0x", "09", "_1", "1_", "1__0", " 1"] {
            assert_eq!(parse_go_int(text), Err(PARSE_ERROR), "{text:?}");
        }
        for text in ["9223372036854775808", "99999999999999999999999"] {
            assert_eq!(parse_go_int(text), Err(OUT_OF_RANGE), "{text}");
        }
    }

    #[test]
    fn usage_is_in_print_defaults_layout() {
        let text = usage();
        assert!(
            text.starts_with("Usage of helion-issue-op-cert:\n  -insecure-skip-verify\n    \t"),
            "{text}"
        );
        assert!(text.contains("\n  -ttl-days int\n    \tCertificate lifetime"));
    }
}
