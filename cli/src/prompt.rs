//! Questions for the person at the terminal: one typed line, read from the
//! controlling terminal and never from stdin, so a pipe, a file or a script
//! cannot answer them. A code shown on another device is always typed by a
//! person, never read from what this device received (docs/guidelines/
//! keys.md K8; docs/guidelines/mirror.md M7).

use std::io::{BufRead, BufReader, Read, Write};

use crate::out::Out;

/// Prints `label` on the controlling terminal and reads one line from it:
/// trimmed, at most `max` characters, refused when empty, when the
/// terminal has ended, or with `no_terminal` when there is none.
pub fn ask(label: &str, max: usize) -> Result<String, Out> {
    ask_on(&mut terminal()?, label, max)
}

/// [`ask`] on a terminal opened earlier, so a command that will need a
/// person can refuse a missing one before it starts anything.
pub fn ask_on(terminal: &mut std::fs::File, label: &str, max: usize) -> Result<String, Out> {
    let _ = write!(terminal, "{label}: ");
    let _ = terminal.flush();
    ask_from(&mut BufReader::new(terminal), max)
}

/// The controlling terminal; `no_terminal` when there is none.
pub fn terminal() -> Result<std::fs::File, Out> {
    let none = || {
        Out::error(
            "no_terminal",
            "this needs a person at a terminal; run it in one, not from a script or a service",
        )
    };
    #[cfg(unix)]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|_| none())
    }
    #[cfg(not(unix))]
    {
        Err(none())
    }
}

/// Asks the person to type `word` exactly (at the terminal) and refuses
/// anything else; no flag or pipe answers for them (M7).
pub fn confirm_word(label: &str, word: &str) -> Result<(), Out> {
    let typed = ask(&format!("{label}. Type {word} to go on"), 64)?;
    confirmed(&typed, word)
}

fn confirmed(typed: &str, word: &str) -> Result<(), Out> {
    if typed == word {
        Ok(())
    } else {
        Err(Out::error(
            "cancelled",
            format!("{word} was not typed; nothing changed"),
        ))
    }
}

fn ask_from(reader: &mut impl BufRead, max: usize) -> Result<String, Out> {
    // A character is at most four bytes, plus "\r\n".
    let limit = max.saturating_mul(4).saturating_add(2);
    let mut line = String::new();
    let read = reader
        .take(limit as u64)
        .read_line(&mut line)
        .map_err(|_| Out::error("invalid", "could not read a line from the terminal"))?;
    if read == 0 {
        return Err(Out::error(
            "invalid",
            "the terminal ended before a line was typed",
        ));
    }
    if read == limit && !line.ends_with('\n') {
        return Err(too_long(max));
    }
    let typed = line.trim();
    if typed.is_empty() {
        return Err(Out::error("invalid", "nothing was typed"));
    }
    if typed.chars().count() > max {
        return Err(too_long(max));
    }
    Ok(typed.to_owned())
}

fn too_long(max: usize) -> Out {
    Out::error("invalid", format!("type at most {max} characters"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(input: &str, max: usize) -> Result<String, Out> {
        ask_from(&mut input.as_bytes(), max)
    }

    #[test]
    fn ask_trims_one_line() {
        assert_eq!(
            typed("  4821 0937 \nnext\n", 64).ok().as_deref(),
            Some("4821 0937")
        );
        assert_eq!(typed("last", 64).ok().as_deref(), Some("last"));
    }

    #[test]
    fn ask_refuses_empty_eof_and_over_length() {
        assert!(typed("   \n", 64).is_err());
        assert!(typed("", 64).is_err());
        assert!(typed("12345\n", 4).is_err());
        assert!(typed(&"9".repeat(500), 4).is_err());
        assert_eq!(typed("1234\n", 4).ok().as_deref(), Some("1234"));
    }

    #[test]
    fn confirm_word_needs_the_exact_word() {
        assert!(confirmed("approve", "approve").is_ok());
        for typed in ["Approve", "yes", "approved", "y"] {
            assert!(matches!(
                confirmed(typed, "approve"),
                Err(Out::Error {
                    code: "cancelled",
                    ..
                })
            ));
        }
    }
}
