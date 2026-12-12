//! How a setting's value is read (docs/threesix-lineage.md "Kept as is"):
//! a limit, a size a table holds, and an on/off switch. A bad value names
//! the variable and the reason, never the value.

use std::str::FromStr;

use super::ConfigError;

/// A limit: a whole number greater than zero.
pub(super) fn number<T>(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: T,
) -> Result<T, ConfigError>
where
    T: FromStr + PartialOrd + Default,
{
    let Some(value) = get(name) else {
        return Ok(default);
    };
    value
        .parse()
        .ok()
        .filter(|parsed| *parsed > T::default())
        .ok_or(ConfigError::Invalid {
            name,
            reason: "must be a whole number greater than zero",
        })
}

/// An on/off setting: off unless set.
pub(super) fn switch(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<bool, ConfigError> {
    match get(name).as_deref() {
        None | Some("off") => Ok(false),
        Some("on") => Ok(true),
        Some(_) => Err(ConfigError::Invalid {
            name,
            reason: "must be on or off",
        }),
    }
}
