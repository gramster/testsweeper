mod v1;

use base64::DecodeError;
use serde::{Deserialize, Serialize};
use serde_json::Serializer as JsonSerializer;
use std::fs;
use std::io;
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

pub use v1::{
    AnalysisArtifactV1, BitmapV1, BuildPlatformV1, CampaignPhaseV1, CampaignStatusV1, CampaignV1,
    DiagnosticV1, MutationSummaryV1, OutcomeV1, ParetoPointV1, PortfolioEvidenceV1,
    PortfolioNameV1, PortfolioV1, SelectionEvidenceV1, SignalElementV1, SignalFamilyV1, TestKeyV1,
    TestObservationV1, ValidationV1,
};

// `Eq` is deliberately not derived here: `AnalysisArtifactV1` now carries an
// `Option<f64>` (mutation quality) with no `Eq` impl.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ArtifactEnvelope {
    pub schema_major: u16,
    pub schema_minor: u16,
    pub analysis: AnalysisArtifactV1,
}

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("artifact schema major version {0} is unsupported")]
    UnsupportedMajor(u16),
    #[error("unsupported artifact schema version {major}.{minor} for writing")]
    InvalidEnvelopeVersion { major: u16, minor: u16 },
    #[error("bitmap encoding {0:?} is unsupported")]
    UnsupportedBitmapEncoding(String),
    #[error("artifact JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("artifact base64 payload is invalid: {0}")]
    Base64(#[from] DecodeError),
    #[error("artifact bitmap payload is invalid: {0}")]
    Bitmap(#[source] io::Error),
    #[error("artifact I/O failed: {0}")]
    Io(#[source] io::Error),
}

impl PartialEq for ArtifactError {
    fn eq(&self, other: &Self) -> bool {
        use ArtifactError::{
            Base64, Bitmap, InvalidEnvelopeVersion, Io, Json, UnsupportedBitmapEncoding,
            UnsupportedMajor,
        };

        match (self, other) {
            (UnsupportedMajor(left), UnsupportedMajor(right)) => left == right,
            (
                InvalidEnvelopeVersion {
                    major: left_major,
                    minor: left_minor,
                },
                InvalidEnvelopeVersion {
                    major: right_major,
                    minor: right_minor,
                },
            ) => left_major == right_major && left_minor == right_minor,
            (UnsupportedBitmapEncoding(left), UnsupportedBitmapEncoding(right)) => left == right,
            (Json(left), Json(right)) => left.to_string() == right.to_string(),
            (Base64(left), Base64(right)) => left.to_string() == right.to_string(),
            (Bitmap(left), Bitmap(right)) | (Io(left), Io(right)) => left.kind() == right.kind(),
            _ => false,
        }
    }
}

impl Eq for ArtifactError {}

#[derive(Debug, Deserialize)]
struct VersionEnvelope {
    schema_major: u16,
}

const SCHEMA_MAJOR: u16 = 1;
const SCHEMA_MINOR: u16 = 0;

pub fn to_vec(artifact: &ArtifactEnvelope) -> Result<Vec<u8>, ArtifactError> {
    artifact.validate_for_write()?;
    let mut bytes = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"  ");
    let mut serializer = JsonSerializer::with_formatter(&mut bytes, formatter);
    artifact.serialize(&mut serializer)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn from_slice(bytes: &[u8]) -> Result<ArtifactEnvelope, ArtifactError> {
    let version = serde_json::from_slice::<VersionEnvelope>(bytes)?;
    if version.schema_major != SCHEMA_MAJOR {
        return Err(ArtifactError::UnsupportedMajor(version.schema_major));
    }

    let artifact: ArtifactEnvelope = serde_json::from_slice(bytes).map_err(ArtifactError::from)?;
    validate_analysis(&artifact.analysis)?;
    Ok(artifact)
}

pub fn save_json(path: impl AsRef<Path>, artifact: &ArtifactEnvelope) -> Result<(), ArtifactError> {
    let path = path.as_ref();
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("artifact.json");
    let temp_path = path.with_file_name(format!(".{filename}.{}.tmp", Uuid::now_v7().simple()));
    let bytes = to_vec(artifact)?;
    let result = fs::write(&temp_path, bytes).and_then(|()| fs::rename(&temp_path, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result.map_err(ArtifactError::from)
}

pub fn load_json(path: impl AsRef<Path>) -> Result<ArtifactEnvelope, ArtifactError> {
    let bytes = fs::read(path).map_err(ArtifactError::from)?;
    from_slice(&bytes)
}

impl ArtifactEnvelope {
    pub fn v1(analysis: AnalysisArtifactV1) -> Self {
        Self {
            schema_major: SCHEMA_MAJOR,
            schema_minor: SCHEMA_MINOR,
            analysis,
        }
    }

    fn validate_for_write(&self) -> Result<(), ArtifactError> {
        if self.schema_major == SCHEMA_MAJOR && self.schema_minor == SCHEMA_MINOR {
            return Ok(());
        }

        Err(ArtifactError::InvalidEnvelopeVersion {
            major: self.schema_major,
            minor: self.schema_minor,
        })
    }
}

impl From<io::Error> for ArtifactError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Serialize for ArtifactEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.validate_for_write()
            .map_err(serde::ser::Error::custom)?;

        #[derive(Serialize)]
        struct ArtifactEnvelopeRef<'a> {
            schema_major: u16,
            schema_minor: u16,
            analysis: &'a AnalysisArtifactV1,
        }

        ArtifactEnvelopeRef {
            schema_major: self.schema_major,
            schema_minor: self.schema_minor,
            analysis: &self.analysis,
        }
        .serialize(serializer)
    }
}

fn validate_analysis(analysis: &AnalysisArtifactV1) -> Result<(), ArtifactError> {
    for observation in &analysis.tests {
        for bitmap in observation.signals.values() {
            bitmap.to_bitmap()?;
        }
    }
    if let Some(validation) = &analysis.validation {
        for bitmap in validation.missing.values() {
            bitmap.to_bitmap()?;
        }
        for bitmap in validation.unexpected.values() {
            bitmap.to_bitmap()?;
        }
    }

    Ok(())
}
