//! `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement-tier parsing.

use std::fmt;
use std::str::FromStr;

use crate::error::{Error, Result};

/// The three possible enforcement postures for the WebAuthn gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tier {
    /// WebAuthn is disabled. Default.
    #[default]
    Off,
    /// WebAuthn is enabled but failures are logged, not rejected.
    Warn,
    /// WebAuthn is required; requests without a valid assertion are rejected.
    On,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tier::Off => f.write_str("off"),
            Tier::Warn => f.write_str("warn"),
            Tier::On => f.write_str("on"),
        }
    }
}

impl FromStr for Tier {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_lowercase().as_str() {
            "off" => Ok(Tier::Off),
            "warn" => Ok(Tier::Warn),
            "on" => Ok(Tier::On),
            _ => Err(Error::InvalidTier(s.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_str_all_cases() {
        assert_eq!("off".parse::<Tier>().unwrap(), Tier::Off);
        assert_eq!("warn".parse::<Tier>().unwrap(), Tier::Warn);
        assert_eq!("on".parse::<Tier>().unwrap(), Tier::On);
        assert_eq!("OFF".parse::<Tier>().unwrap(), Tier::Off);
        assert_eq!("  On  ".parse::<Tier>().unwrap(), Tier::On);
    }

    #[test]
    fn from_str_invalid_errors() {
        assert!(matches!(
            "required".parse::<Tier>(),
            Err(Error::InvalidTier(_))
        ));
    }

    #[test]
    fn display_round_trip() {
        for tier in [Tier::Off, Tier::Warn, Tier::On] {
            assert_eq!(tier.to_string().parse::<Tier>().unwrap(), tier);
        }
    }

    #[test]
    fn default_is_off() {
        assert_eq!(Tier::default(), Tier::Off);
    }
}
