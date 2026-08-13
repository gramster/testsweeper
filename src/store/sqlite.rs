use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::{
    Campaign, CampaignFingerprint, CampaignId, CampaignPhase, CampaignStatus,
    SignalElementDescriptor, SignalFamily, TestKey, TestObservation,
};

use super::{
    CampaignSeed, HistorySample, MutantOutcome, MutantRecord, RefreshMode, StoreError, StoreResult,
    StoredCampaign, StoredSignalElement, campaign_phase_from_str, campaign_phase_to_str,
    campaign_status_from_str, campaign_status_to_str, mutant_outcome_from_str,
    mutant_outcome_to_str, outcome_from_str, outcome_to_str,
};

const SCHEMA: &str = include_str!("schema.sql");

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        ensure_parent_directory(path)?;

        let connection = Connection::open(path)?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    pub fn begin_or_resume(
        &mut self,
        seed: &CampaignSeed,
        refresh_mode: RefreshMode,
    ) -> StoreResult<Campaign> {
        let newest = self
            .connection
            .query_row(
                "SELECT id, phase, status
                 FROM campaigns
                 WHERE fingerprint = ?1
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT 1",
                params![seed.fingerprint.0],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;

        if let Some((id, phase, status)) = newest {
            let status = campaign_status_from_str(&status)?;
            if refresh_mode == RefreshMode::Reuse
                && matches!(
                    status,
                    CampaignStatus::InProgress | CampaignStatus::Incomplete
                )
            {
                return Ok(Campaign {
                    id: CampaignId(id),
                    fingerprint: seed.fingerprint.clone(),
                    phase: campaign_phase_from_str(&phase)?,
                    status,
                    observations: Vec::new(),
                });
            }

            if refresh_mode == RefreshMode::Reuse && status == CampaignStatus::Complete {
                return Ok(Campaign {
                    id: CampaignId(id),
                    fingerprint: seed.fingerprint.clone(),
                    phase: campaign_phase_from_str(&phase)?,
                    status,
                    observations: Vec::new(),
                });
            }
        }

        let now = now_timestamp()?;
        let id = CampaignId(format!("campaign-{}", now));
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO campaigns (
                id,
                fingerprint,
                semantic_fingerprint,
                environment_key,
                phase,
                status,
                metadata_json,
                created_at,
                updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                id.0,
                seed.fingerprint.0,
                seed.semantic_fingerprint,
                serde_json::to_string(&seed.environment)?,
                campaign_phase_to_str(CampaignPhase::Baseline),
                campaign_status_to_str(CampaignStatus::InProgress),
                serde_json::to_string(&seed.metadata)?,
                now,
            ],
        )?;
        transaction.commit()?;

        Ok(Campaign {
            id,
            fingerprint: seed.fingerprint.clone(),
            phase: CampaignPhase::Baseline,
            status: CampaignStatus::InProgress,
            observations: Vec::new(),
        })
    }

    pub fn save_observation(
        &mut self,
        campaign_id: &CampaignId,
        observation: &TestObservation,
    ) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO observations (
                campaign_id,
                test_key,
                outcome,
                duration_ms,
                instrumented_duration_ms,
                signals_json,
                diagnostics_path
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
            ON CONFLICT(campaign_id, test_key) DO UPDATE SET
                outcome = excluded.outcome,
                duration_ms = excluded.duration_ms,
                instrumented_duration_ms = excluded.instrumented_duration_ms,
                signals_json = excluded.signals_json,
                diagnostics_path = excluded.diagnostics_path",
            params![
                campaign_id.0,
                serde_json::to_string(&observation.key)?,
                outcome_to_str(observation.outcome),
                to_i64(observation.duration_ms)?,
                observation
                    .instrumented_duration_ms
                    .map(to_i64)
                    .transpose()?,
                serde_json::to_string(&observation.signals)?,
            ],
        )?;
        transaction.execute(
            "UPDATE campaigns SET updated_at = ?2 WHERE id = ?1",
            params![campaign_id.0, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn save_mutant(
        &mut self,
        campaign_id: &CampaignId,
        mutant: &MutantRecord,
    ) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO mutants (
                campaign_id, mutant_id, file, start_line, start_col, end_line, end_col, genre, diff
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(campaign_id, mutant_id) DO NOTHING",
            params![
                campaign_id.0,
                mutant.mutant_id,
                mutant.file,
                i64::from(mutant.span.start_line),
                i64::from(mutant.span.start_col),
                i64::from(mutant.span.end_line),
                i64::from(mutant.span.end_col),
                mutant.genre,
                mutant.diff,
            ],
        )?;
        transaction.execute(
            "UPDATE campaigns SET updated_at = ?2 WHERE id = ?1",
            params![campaign_id.0, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn save_mutant_result(
        &mut self,
        campaign_id: &CampaignId,
        mutant_id: &str,
        test_key: &TestKey,
        outcome: MutantOutcome,
    ) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO mutant_results (campaign_id, mutant_id, test_key, outcome)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(campaign_id, mutant_id, test_key) DO UPDATE SET outcome = excluded.outcome",
            params![
                campaign_id.0,
                mutant_id,
                serde_json::to_string(test_key)?,
                mutant_outcome_to_str(outcome),
            ],
        )?;
        transaction.execute(
            "UPDATE campaigns SET updated_at = ?2 WHERE id = ?1",
            params![campaign_id.0, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn completed_mutant_results(
        &self,
        campaign_id: &CampaignId,
    ) -> StoreResult<BTreeSet<(String, TestKey)>> {
        let mut statement = self
            .connection
            .prepare("SELECT mutant_id, test_key FROM mutant_results WHERE campaign_id = ?1")?;
        let rows = statement.query_map(params![campaign_id.0], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut pairs = BTreeSet::new();
        for row in rows {
            let (mutant_id, test_key_json) = row?;
            pairs.insert((mutant_id, serde_json::from_str(&test_key_json)?));
        }
        Ok(pairs)
    }

    pub fn mutant_results(
        &self,
        campaign_id: &CampaignId,
    ) -> StoreResult<Vec<(String, TestKey, MutantOutcome)>> {
        let mut statement = self.connection.prepare(
            "SELECT mutant_id, test_key, outcome FROM mutant_results WHERE campaign_id = ?1",
        )?;
        let rows = statement.query_map(params![campaign_id.0], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut results = Vec::new();
        for row in rows {
            let (mutant_id, test_key_json, outcome_str) = row?;
            results.push((
                mutant_id,
                serde_json::from_str(&test_key_json)?,
                mutant_outcome_from_str(&outcome_str)?,
            ));
        }
        Ok(results)
    }

    pub fn stored_mutants(&self, campaign_id: &CampaignId) -> StoreResult<Vec<MutantRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT mutant_id, file, start_line, start_col, end_line, end_col, genre, diff
             FROM mutants WHERE campaign_id = ?1 ORDER BY mutant_id ASC",
        )?;
        let rows = statement.query_map(params![campaign_id.0], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
            ))
        })?;
        let mut mutants = Vec::new();
        for row in rows {
            let (mutant_id, file, start_line, start_col, end_line, end_col, genre, diff) = row?;
            mutants.push(MutantRecord {
                mutant_id,
                file,
                span: crate::rust::SourceSpan::new(
                    to_u32(start_line)?,
                    to_u32(start_col)?,
                    to_u32(end_line)?,
                    to_u32(end_col)?,
                ),
                genre,
                diff,
            });
        }
        Ok(mutants)
    }

    /// Discards every mutant and mutant result recorded for `campaign_id`.
    /// This is what `mutate --refresh` uses to start a campaign's mutation
    /// testing over from scratch. Both tables are cleared explicitly rather
    /// than relying on `mutant_results`' `ON DELETE CASCADE`, since this
    /// connection never enables `PRAGMA foreign_keys` (SQLite's default is
    /// off), so the cascade would not fire and the results would be
    /// orphaned instead of deleted.
    pub fn clear_mutants(&mut self, campaign_id: &CampaignId) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM mutant_results WHERE campaign_id = ?1",
            params![campaign_id.0],
        )?;
        transaction.execute(
            "DELETE FROM mutants WHERE campaign_id = ?1",
            params![campaign_id.0],
        )?;
        transaction.execute(
            "UPDATE campaigns SET updated_at = ?2 WHERE id = ?1",
            params![campaign_id.0, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn intern_elements(
        &mut self,
        campaign_id: &CampaignId,
        elements: &[SignalElementDescriptor],
    ) -> StoreResult<BTreeMap<String, u32>> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut assignments = BTreeMap::new();
        // Caches the next element_id per family so it's queried from the
        // table at most once per family per call, then incremented locally,
        // instead of rescanning signal_elements for every new element.
        let mut next_ids = BTreeMap::<SignalFamily, u32>::new();

        for element in elements {
            let family = signal_family_to_str(element.family);
            if let Some(existing) = transaction
                .query_row(
                    "SELECT element_id
                     FROM signal_elements
                     WHERE campaign_id = ?1 AND family = ?2 AND canonical_key = ?3",
                    params![campaign_id.0, family, element.canonical_key],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
            {
                assignments.insert(element.canonical_key.clone(), to_u32(existing)?);
                continue;
            }

            let next = match next_ids.get(&element.family) {
                Some(cached) => *cached,
                None => {
                    let queried = transaction.query_row(
                        "SELECT COALESCE(MAX(element_id), 0) + 1
                         FROM signal_elements
                         WHERE campaign_id = ?1 AND family = ?2",
                        params![campaign_id.0, family],
                        |row| row.get::<_, i64>(0),
                    )?;
                    to_u32(queried)?
                }
            };
            next_ids.insert(element.family, next + 1);
            transaction.execute(
                "INSERT INTO signal_elements (
                    campaign_id,
                    family,
                    element_id,
                    canonical_key,
                    display_json
                ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    campaign_id.0,
                    family,
                    i64::from(next),
                    element.canonical_key,
                    serde_json::to_string(&element.display)?,
                ],
            )?;
            assignments.insert(element.canonical_key.clone(), next);
        }

        transaction.execute(
            "UPDATE campaigns SET updated_at = ?2 WHERE id = ?1",
            params![campaign_id.0, now],
        )?;
        transaction.commit()?;
        Ok(assignments)
    }

    pub fn completed_keys(&self, campaign_id: &CampaignId) -> StoreResult<BTreeSet<TestKey>> {
        let mut statement = self.connection.prepare(
            "SELECT test_key
             FROM observations
             WHERE campaign_id = ?1
             ORDER BY test_key ASC",
        )?;
        let rows = statement.query_map(params![campaign_id.0], |row| row.get::<_, String>(0))?;
        let mut keys = BTreeSet::new();
        for row in rows {
            keys.insert(serde_json::from_str(&row?)?);
        }
        Ok(keys)
    }

    pub fn set_phase(&mut self, campaign_id: &CampaignId, phase: CampaignPhase) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE campaigns
             SET phase = ?2, status = ?3, updated_at = ?4
             WHERE id = ?1",
            params![
                campaign_id.0,
                campaign_phase_to_str(phase),
                campaign_status_to_str(CampaignStatus::InProgress),
                now,
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn finish(&mut self, campaign_id: &CampaignId, status: CampaignStatus) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE campaigns
             SET status = ?2, updated_at = ?3
             WHERE id = ?1",
            params![campaign_id.0, campaign_status_to_str(status), now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn update_metadata(
        &mut self,
        campaign_id: &CampaignId,
        metadata: serde_json::Value,
    ) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE campaigns
             SET metadata_json = ?2, updated_at = ?3
             WHERE id = ?1",
            params![campaign_id.0, serde_json::to_string(&metadata)?, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Commits the final campaign status together with its report-state
    /// metadata in a single transaction, so a crash between the two can
    /// never leave a `Complete` campaign without the report state that
    /// certifies it (which would otherwise make a verified Exact portfolio
    /// manifest look unverified on the next `report`/`run`).
    pub fn finish_with_metadata(
        &mut self,
        campaign_id: &CampaignId,
        status: CampaignStatus,
        metadata: serde_json::Value,
    ) -> StoreResult<()> {
        let now = now_timestamp()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE campaigns
             SET status = ?2, metadata_json = ?3, updated_at = ?4
             WHERE id = ?1",
            params![
                campaign_id.0,
                campaign_status_to_str(status),
                serde_json::to_string(&metadata)?,
                now,
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn load_campaign(&self, campaign_id: &CampaignId) -> StoreResult<StoredCampaign> {
        let header = self
            .connection
            .query_row(
                "SELECT
                    fingerprint,
                    semantic_fingerprint,
                    environment_key,
                    phase,
                    status,
                    metadata_json,
                    created_at,
                    updated_at
                 FROM campaigns
                 WHERE id = ?1",
                params![campaign_id.0],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| StoreError::CampaignNotFound(campaign_id.clone()))?;

        let observations = self.load_observations(campaign_id)?;
        let signal_elements = self.load_signal_elements(campaign_id)?;

        Ok(StoredCampaign {
            campaign: Campaign {
                id: campaign_id.clone(),
                fingerprint: CampaignFingerprint(header.0),
                phase: campaign_phase_from_str(&header.3)?,
                status: campaign_status_from_str(&header.4)?,
                observations,
            },
            semantic_fingerprint: header.1,
            environment: serde_json::from_str(&header.2)?,
            metadata: serde_json::from_str(&header.5)?,
            signal_elements,
            created_at: header.6,
            updated_at: header.7,
        })
    }

    pub fn latest_campaign_id(&self) -> StoreResult<Option<CampaignId>> {
        self.connection
            .query_row(
                "SELECT id
                 FROM campaigns
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map(|id| id.map(CampaignId))
            .map_err(StoreError::from)
    }

    pub fn recent_history(
        &self,
        key: &TestKey,
        environment: &super::EnvironmentKey,
        limit: usize,
    ) -> StoreResult<Vec<HistorySample>> {
        let mut statement = self.connection.prepare(
            "SELECT
                c.semantic_fingerprint,
                o.outcome,
                o.duration_ms,
                c.updated_at
             FROM observations o
             INNER JOIN campaigns c ON c.id = o.campaign_id
             WHERE o.test_key = ?1 AND c.environment_key = ?2
             ORDER BY c.updated_at DESC, c.created_at DESC
             LIMIT ?3",
        )?;
        let key_json = serde_json::to_string(key)?;
        let environment_json = serde_json::to_string(environment)?;
        let rows = statement.query_map(
            params![key_json, environment_json, to_i64(limit as u64)?],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        let mut history = Vec::new();
        for row in rows {
            let (semantic_fingerprint, outcome, duration_ms, observed_at) = row?;
            history.push(HistorySample {
                semantic_fingerprint,
                outcome: outcome_from_str(&outcome)?,
                duration_ms: to_u64(duration_ms)?,
                observed_at,
            });
        }

        Ok(history)
    }

    fn load_observations(&self, campaign_id: &CampaignId) -> StoreResult<Vec<TestObservation>> {
        let mut statement = self.connection.prepare(
            "SELECT test_key, outcome, duration_ms, instrumented_duration_ms, signals_json
             FROM observations
             WHERE campaign_id = ?1
             ORDER BY test_key ASC",
        )?;
        let rows = statement.query_map(params![campaign_id.0], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;

        let mut observations = Vec::new();
        for row in rows {
            let (key, outcome, duration_ms, instrumented_duration_ms, signals) = row?;
            observations.push(TestObservation {
                key: serde_json::from_str(&key)?,
                outcome: outcome_from_str(&outcome)?,
                duration_ms: to_u64(duration_ms)?,
                instrumented_duration_ms: instrumented_duration_ms.map(to_u64).transpose()?,
                signals: serde_json::from_str(&signals)?,
            });
        }

        Ok(observations)
    }

    fn load_signal_elements(
        &self,
        campaign_id: &CampaignId,
    ) -> StoreResult<Vec<StoredSignalElement>> {
        let mut statement = self.connection.prepare(
            "SELECT family, element_id, canonical_key, display_json
             FROM signal_elements
             WHERE campaign_id = ?1
             ORDER BY family ASC, element_id ASC",
        )?;
        let rows = statement.query_map(params![campaign_id.0], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;

        let mut elements = Vec::new();
        for row in rows {
            let (family, element_id, canonical_key, display) = row?;
            elements.push(StoredSignalElement {
                family: signal_family_from_str(&family)?,
                element_id: to_u32(element_id)?,
                canonical_key,
                display: serde_json::from_str(&display)?,
            });
        }

        Ok(elements)
    }
}

fn now_timestamp() -> StoreResult<String> {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| StoreError::Clock)?
        .as_micros();
    Ok(format!("{micros:020}"))
}

fn to_i64(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|_| StoreError::IntegerOutOfRange(i64::MAX))
}

fn to_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| StoreError::NegativeInteger(value))
}

fn to_u32(value: i64) -> StoreResult<u32> {
    u32::try_from(value).map_err(|_| {
        if value.is_negative() {
            StoreError::NegativeInteger(value)
        } else {
            StoreError::IntegerOutOfRange(value)
        }
    })
}

fn signal_family_to_str(family: SignalFamily) -> &'static str {
    match family {
        SignalFamily::Regions => "regions",
        SignalFamily::Branches => "branches",
    }
}

fn signal_family_from_str(value: &str) -> StoreResult<SignalFamily> {
    match value {
        "regions" => Ok(SignalFamily::Regions),
        "branches" => Ok(SignalFamily::Branches),
        _ => Err(StoreError::InvalidFingerprintInput(format!(
            "unknown signal family {value:?}"
        ))),
    }
}

fn ensure_parent_directory(path: &Path) -> StoreResult<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn ensure_parent_directory_skips_empty_relative_parents() {
        super::ensure_parent_directory(Path::new("cache.sqlite")).unwrap();
    }
}
