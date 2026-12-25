use crate::StoreError;
use crate::plugins::PluginError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupReceiptKind {
    Prepare,
    Delete,
}

impl CleanupReceiptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::Delete => "delete",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "prepare" => Ok(Self::Prepare),
            "delete" => Ok(Self::Delete),
            _ => Err(PluginError::Invalid("invalid cleanup receipt kind").into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupReceiptStage {
    Preparing,
    Prepared,
    Entering,
    Deleting,
    AbsenceVerified,
    Partial,
    Settled,
    NoEffect,
}

impl CleanupReceiptStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Prepared => "prepared",
            Self::Entering => "entering",
            Self::Deleting => "deleting",
            Self::AbsenceVerified => "absence_verified",
            Self::Partial => "partial",
            Self::Settled => "settled",
            Self::NoEffect => "no_effect",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "preparing" => Ok(Self::Preparing),
            "prepared" => Ok(Self::Prepared),
            "entering" => Ok(Self::Entering),
            "deleting" => Ok(Self::Deleting),
            "absence_verified" => Ok(Self::AbsenceVerified),
            "partial" => Ok(Self::Partial),
            "settled" => Ok(Self::Settled),
            "no_effect" => Ok(Self::NoEffect),
            _ => Err(PluginError::Invalid("invalid cleanup receipt stage").into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupReceiptOrigin {
    Manual,
    Auto,
}

impl CleanupReceiptOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "manual" => Ok(Self::Manual),
            "auto" => Ok(Self::Auto),
            _ => Err(PluginError::Invalid("invalid cleanup receipt origin").into()),
        }
    }
}
