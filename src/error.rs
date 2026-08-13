use thiserror::Error;

use crate::rust::DoctorError;
use crate::workflow::WorkflowError;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("{0}")]
    Unavailable(&'static str),
    #[error(transparent)]
    Doctor(#[from] DoctorError),
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    #[error("application I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to install Ctrl-C handler: {0}")]
    CtrlC(#[from] ctrlc::Error),
}

impl AppError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Workflow(error) => error.exit_code(),
            Self::Unavailable(_) | Self::Doctor(_) | Self::Io(_) | Self::CtrlC(_) => 2,
        }
    }
}
