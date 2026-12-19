//! Grok Build owns the agent loop. Only the desktop can configure or initiate jobs.
mod client;
pub(crate) mod delegate;
pub(crate) mod runtime;

use crate::{
    db::{Db, new_id},
    providers,
};
use anyhow::{Result, anyhow, ensure};
use client::Client;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

const ACCOUNT: &str = "grok-cloud.connection";
const DEFAULTS: &str = "defaults";
static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Config {
    pub repo: String,
    pub starting_ref: String,
    pub model: String,
    pub target: String,
    pub name: String,
    #[serde(default)]
    pub connection: String,
}

impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.starting_ref.chars().any(char::is_control),
            "Invalid starting ref"
        );
        client::create_body(
            "validate",
            &self.repo,
            &self.starting_ref,
            &self.model,
            &[],
            &self.target,
            &self.name,
        )?;
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Status {
    connected: bool,
    models: Vec<String>,
    config: Config,
}

fn read<T: serde::de::DeserializeOwned>(db: &Db, id: &str) -> Result<Option<T>> {
    let value: Option<String> = db.with_conn(|c| {
        c.query_row("SELECT record FROM grok_cloud WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()
    })?;
    Ok(value.map(|s| serde_json::from_str(&s)).transpose()?)
}

fn write(db: &Db, id: &str, value: &impl Serialize) -> Result<()> {
    let json = serde_json::to_string(value)?;
    db.with_conn(|c| {
        c.execute(
            "INSERT INTO grok_cloud(id,record) VALUES(?1,?2)
         ON CONFLICT(id) DO UPDATE SET record=excluded.record",
            [id, &json],
        )
    })?;
    Ok(())
}

// Credential generation and key are one vault value. Replacing a key cannot
// silently transfer a conversation to another account, even after a crash.
fn credential() -> Result<Option<(String, String)>> {
    providers::keyring_try_get(ACCOUNT)
        .map_err(|_| anyhow!("Could not read the Grok Build Cloud keychain entry"))?
        .map(|s| serde_json::from_str(&s).map_err(|_| anyhow!("Reconnect Grok Build Cloud")))
        .transpose()
}

pub(crate) fn configured(db: &Db) -> Option<Config> {
    let saved: Status = read(db, DEFAULTS).ok()??;
    (saved.connected && saved.config.validate().is_ok()).then_some(saved.config)
}

pub(crate) fn status(db: &Db) -> Result<Status> {
    let mut saved: Status = read(db, DEFAULTS)?.unwrap_or_else(|| Status {
        config: Config {
            target: "cloud".into(),
            ..Default::default()
        },
        ..Default::default()
    });
    saved.connected = saved.connected
        && credential()?.is_some_and(|(generation, _)| generation == saved.config.connection);
    Ok(saved)
}

pub(crate) async fn save(db: &Db, key: Option<String>, mut config: Config) -> Result<Status> {
    let _guard = WRITER.lock().await;
    let replacing = key.is_some();
    let (generation, key) = match key {
        Some(key) => (new_id(), key),
        None => credential()?.ok_or_else(|| anyhow!("Connect Grok Build Cloud first"))?,
    };
    config.connection = generation.clone();
    // Never store a credential-bearing URL, including on the discovery pass.
    let mut check = config.clone();
    if check.model.is_empty() {
        check.model = "discovery".into();
        if check.repo.is_empty() {
            check.repo = "https://example.invalid/org/repo".into();
        }
        if check.starting_ref.is_empty() {
            check.starting_ref = "main".into();
        }
    }
    check.validate()?;
    let models = Client::new(key.clone())?.models().await?;
    ensure!(
        config.model.is_empty() || models.contains(&config.model),
        "Select a model available to this account"
    );
    if replacing {
        ensure!(
            providers::keyring_set(ACCOUNT, &serde_json::to_string(&(generation, key))?),
            "Could not store the Grok Build Cloud credential"
        );
    }
    let result = Status {
        config,
        models,
        connected: true,
    };
    write(db, DEFAULTS, &result)?;
    Ok(result)
}

pub(crate) async fn disconnect(db: &Db) -> Result<()> {
    let _guard = WRITER.lock().await;
    providers::keyring_delete(ACCOUNT).into_result()?;
    db.with_conn(|c| c.execute("DELETE FROM grok_cloud WHERE id=?1", [DEFAULTS]))?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Job {
    id: String,
    revision: u64,
    pub config: Config,
    agent: String,
    run: String,
    cursor: Option<String>,
    active: bool,
    submitting: bool,
    #[serde(default)]
    reply: String,
}

impl Job {
    pub(crate) fn new(id: String, config: Config) -> Self {
        Self {
            id,
            revision: 0,
            config,
            agent: String::new(),
            run: String::new(),
            cursor: None,
            active: false,
            submitting: false,
            reply: String::new(),
        }
    }

    pub(crate) fn load(db: &Db, id: &str) -> Result<Self> {
        let job: Self = read(db, id)?.ok_or_else(|| {
            anyhow!("No local Grok Build Cloud job. Create a new session on the connected desktop.")
        })?;
        ensure!(job.id == id, "Invalid cloud job");
        Ok(job)
    }

    // An old watcher must not roll back a replacement's cursor or submit a second POST.
    pub(crate) fn save(&mut self, db: &Db) -> Result<()> {
        let owner = self
            .id
            .strip_prefix("native:")
            .and_then(|s| s.split_once(':'))
            .map_or(self.id.as_str(), |(session, _)| session);
        let previous = self.revision;
        self.revision += 1;
        let record = serde_json::to_string(self)?;
        let updated = db.with_conn(|c| {
            if previous == 0 {
                c.execute("INSERT INTO grok_cloud(id,session_id,record) VALUES(?1,?2,?3)",
                    [&self.id, owner, &record])
            } else {
                c.execute("UPDATE grok_cloud SET record=?1 WHERE id=?2 AND json_extract(record, '$.revision')=?3",
                    rusqlite::params![record, self.id, previous])
            }
        });
        if !matches!(updated, Ok(1)) {
            self.revision = previous;
            updated?;
            anyhow::bail!("Cloud session changed or was deleted. Reopen the session.");
        }
        Ok(())
    }

    pub(super) fn preflight(&self) -> Result<()> {
        self.client().map(drop)
    }

    fn client(&self) -> Result<Client> {
        self.config.validate()?;
        let (generation, key) =
            credential()?.ok_or_else(|| anyhow!("Connect Grok Build Cloud first"))?;
        ensure!(
            generation == self.config.connection,
            "The Grok Build Cloud connection changed. Start a new session."
        );
        Client::new(key)
    }

    // Persist intent before crossing the network. Ambiguous POSTs must never
    // be retried automatically, including after an app or runtime restart.
    async fn submit(&mut self, db: &Db, prompt: &str) -> Result<()> {
        ensure!(!prompt.trim().is_empty(), "Enter a prompt");
        ensure!(
            !self.active && !self.submitting,
            "Check the previous run in Grok Build before starting another session"
        );
        let client = self.client()?;
        self.submitting = true;
        self.save(db)?;
        let c = &self.config;
        let response = if self.agent.is_empty() {
            client
                .create(
                    prompt,
                    &c.repo,
                    &c.starting_ref,
                    &c.model,
                    &c.target,
                    &c.name,
                )
                .await
        } else {
            client
                .followup(&self.agent, prompt)
                .await
                .map(|run| (self.agent.clone(), run))
        };
        (self.agent, self.run) = match response {
            Ok(ids) => ids,
            Err(error) if client::not_dispatched(&error) => {
                self.submitting = false;
                self.save(db)?;
                return Err(error);
            }
            Err(error) => {
                return Err(anyhow!(
                    "{error}. Dispatch could not be confirmed. Check Grok Build before starting a new session."
                ));
            }
        };
        self.cursor = None;
        self.reply.clear();
        self.active = true;
        self.submitting = false;
        self.save(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_jobs_pin_defaults_and_resume_without_secrets() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let config = Config {
            repo: "https://example.org/org/project".into(),
            starting_ref: "staging".into(),
            model: "test".into(),
            target: "pool".into(),
            name: "mac".into(),
            connection: new_id(),
        };
        let session = db
            .create_code_session(".", None, "grok-cloud", "default")
            .unwrap();
        let mut job = Job::new(session.id.clone(), config.clone());
        job.agent = "a".into();
        job.run = "r".into();
        job.cursor = Some("event".into());
        job.active = true;
        job.save(&db).unwrap();
        db.set_setting(&job.id, "forged").unwrap();
        let loaded = Job::load(&db, &job.id).unwrap();
        assert_eq!(loaded.config, config);
        assert_eq!(loaded.cursor.as_deref(), Some("event"));
        assert!(loaded.active);
        assert!(Job::load(&db, "unknown").is_err());
        assert!(loaded.config.validate().is_ok());
        let mut stale = Job::load(&db, &job.id).unwrap();
        job.save(&db).unwrap();
        assert!(stale.save(&db).is_err());
        let mut native = Job::new(
            format!("native:{}:{}", session.id, new_id()),
            config.clone(),
        );
        native.save(&db).unwrap();
        db.delete_code_session(&session.id).unwrap();
        assert!(Job::load(&db, &job.id).is_err());
        assert!(Job::load(&db, &native.id).is_err());
        assert!(job.save(&db).is_err());
        job.config.name.clear();
        assert!(job.config.validate().is_err());
    }
}
