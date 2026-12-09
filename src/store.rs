//! The login database.
//!
//! `loom.json` is what the daemon reads, and it holds the bearer header a
//! signed-in server needs. This file is the other copy: the client
//! registration, the refresh token, and whether the last login worked. The
//! two are written in the same call, so a status read from either agrees.
//!
//! The access token is in both. `loom.json` has to have it, because that is
//! the header the pool sends. The database has it so a status read does not
//! depend on parsing the config. Neither file leaves the state directory.

use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use rusqlite::params;
use rusqlite::Connection;

use crate::config::Config;
use crate::config::{self};

pub fn db_path() -> PathBuf {
    config::state_dir().join("loom.db")
}

pub struct Store {
    conn: Connection,
}

/// The credentials a refresh posts. No access token: the caller writes
/// the new one back through [`Store::signed_in`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshGrant {
    pub client_id: String,
    pub refresh_token: String,
    pub token_endpoint: String,
    pub expires_at: Option<i64>,
}

/// What a status page shows for one server. No token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    pub name: String,
    pub url: String,
    /// `signed-in`, `pending`, `needed`, or `failed`.
    pub auth: String,
    pub scope: Option<String>,
    pub tools: Option<i64>,
    pub error: Option<String>,
    pub signed_in_at: Option<i64>,
    /// Unix time the access token stops being accepted. Absent when the
    /// token endpoint did not say, including a login from before this column.
    pub expires_at: Option<i64>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        // The database holds access and refresh tokens. Restrict it the
        // same way the daemon token is restricted.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        conn.execute_batch("ALTER TABLE servers ADD COLUMN redirect TEXT;")
            .ok();
        conn.execute_batch("ALTER TABLE servers ADD COLUMN expires_at INTEGER;")
            .ok();
        conn.execute_batch("ALTER TABLE servers ADD COLUMN token_endpoint TEXT;")
            .ok();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS servers (
                name TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                auth TEXT NOT NULL,
                scope TEXT,
                client_id TEXT,
                refresh_token TEXT,
                access_token TEXT,
                tools INTEGER,
                redirect TEXT,
                expires_at INTEGER,
                token_endpoint TEXT,
                error TEXT,
                signed_in_at INTEGER,
                updated_at INTEGER NOT NULL
            );",
        )?;
        Ok(Self { conn })
    }

    pub fn open_default() -> Result<Self> {
        Self::open(&db_path())
    }

    /// A server that was just added and has not signed in.
    pub fn added(&self, name: &str, url: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO servers (name, url, auth, updated_at)
             VALUES (?1, ?2, 'needed', ?3)
             ON CONFLICT(name) DO UPDATE SET url = excluded.url, updated_at = excluded.updated_at",
            params![name, url, now()],
        )?;
        Ok(())
    }

    /// The browser step has started. The previous token, if any, stays until
    /// the callback lands, so a second click does not sign the server out.
    pub fn pending(&self, name: &str, client_id: &str, redirect: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE servers SET auth = 'pending', client_id = ?2, redirect = ?3, error = NULL, updated_at = ?4
             WHERE name = ?1",
            params![name, client_id, redirect, now()],
        )?;
        Ok(())
    }

    /// The callback landed and the token worked. Writes the bearer header
    /// into `loom.json` and the same fact into the database.
    #[allow(clippy::too_many_arguments)]
    pub fn signed_in(
        &self,
        cfg_path: &Path,
        name: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        scope: Option<&str>,
        tools: i64,
        expires_at: Option<i64>,
        token_endpoint: &str,
        client_id: Option<&str>,
    ) -> Result<()> {
        let at = now();
        // The database first. A refresh rotates the token, and writing
        // loom.json before this would leave the new bearer in the file and
        // the old refresh token in the database when the write fails.
        self.conn.execute(
            "UPDATE servers
             SET auth = 'signed-in', access_token = ?2, refresh_token = ?3, scope = ?4,
                 tools = ?5, error = NULL, signed_in_at = ?6, updated_at = ?6, expires_at = ?7,
                 token_endpoint = ?8, client_id = COALESCE(NULLIF(client_id, ''), ?9)
             WHERE name = ?1",
            params![
                name,
                access_token,
                refresh_token,
                scope,
                tools,
                at,
                expires_at,
                token_endpoint,
                client_id
            ],
        )?;
        let mut cfg = config::load(cfg_path)?;
        let server = cfg
            .servers
            .iter_mut()
            .find(|s| s.name == name)
            .with_context(|| format!("no server {name} in {}", cfg_path.display()))?;
        server
            .headers
            .insert("Authorization".into(), format!("Bearer {access_token}"));
        config::save(cfg_path, &cfg)?;
        Ok(())
    }

    pub fn failed(&self, name: &str, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE servers SET auth = 'failed', error = ?2, updated_at = ?3 WHERE name = ?1",
            params![name, error, now()],
        )?;
        Ok(())
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM servers WHERE name = ?1", params![name])?;
        Ok(())
    }

    /// The client id, and the redirect it was registered with. `None` when
    /// this server has no row yet, or was added and has not registered: that
    /// row's `client_id` is NULL, which is not a client. A client is only
    /// valid for the redirect it named at registration, so a login whose
    /// callback moved has to register again.
    pub fn client(&self, name: &str) -> Result<Option<(String, Option<String>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT client_id, redirect FROM servers WHERE name = ?1")?;
        let mut rows = stmt.query(params![name])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let client_id: Option<String> = row.get(0)?;
        let redirect: Option<String> = row.get(1)?;
        match client_id {
            Some(id) if !id.is_empty() => Ok(Some((id, redirect))),
            _ => Ok(None),
        }
    }

    /// What a refresh needs, and nothing else. `None` when this server has
    /// no refresh token, which is every login from before refresh existed
    /// and every server that signed in with a pasted bearer.
    pub fn refresh_grant(&self, name: &str) -> Result<Option<RefreshGrant>> {
        let mut stmt = self.conn.prepare(
            "SELECT client_id, refresh_token, token_endpoint, expires_at FROM servers WHERE name = ?1",
        )?;
        let mut rows = stmt.query(params![name])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let client_id: Option<String> = row.get(0)?;
        let refresh_token: Option<String> = row.get(1)?;
        let token_endpoint: Option<String> = row.get(2)?;

        match (client_id, refresh_token, token_endpoint) {
            (Some(client_id), Some(refresh_token), Some(token_endpoint))
                if !client_id.is_empty()
                    && !refresh_token.is_empty()
                    && !token_endpoint.is_empty() =>
            {
                Ok(Some(RefreshGrant {
                    client_id,
                    refresh_token,
                    token_endpoint,
                    expires_at: row.get(3)?,
                }))
            }
            _ => Ok(None),
        }
    }

    pub fn client_id(&self, name: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT client_id FROM servers WHERE name = ?1")?;
        let mut rows = stmt.query(params![name])?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(None),
        }
    }

    pub fn status(&self, name: &str) -> Result<Option<ServerStatus>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, url, auth, scope, tools, error, signed_in_at, expires_at FROM servers WHERE name = ?1",
        )?;
        let mut rows = stmt.query(params![name])?;
        match rows.next()? {
            Some(row) => Ok(Some(read_status(row)?)),
            None => Ok(None),
        }
    }

    pub fn statuses(&self) -> Result<Vec<ServerStatus>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, url, auth, scope, tools, error, signed_in_at, expires_at FROM servers ORDER BY name",
        )?;
        let rows = stmt.query_map([], read_status)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// The bearer header `loom.json` holds for `name`, if it has one.
    pub fn configured_bearer(cfg: &Config, name: &str) -> Option<String> {
        let server = cfg.servers.iter().find(|s| s.name == name)?;
        let header = server.headers.get("Authorization")?;
        let token = header.strip_prefix("Bearer ")?;
        (!token.is_empty()).then(|| token.to_string())
    }
}

fn read_status(row: &rusqlite::Row) -> rusqlite::Result<ServerStatus> {
    Ok(ServerStatus {
        name: row.get(0)?,
        url: row.get(1)?,
        auth: row.get(2)?,
        scope: row.get(3)?,
        tools: row.get(4)?,
        error: row.get(5)?,
        signed_in_at: row.get(6)?,
        expires_at: row.get(7)?,
    })
}

pub fn unix_now() -> i64 {
    now()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerConfig;

    fn fixture(dir: &Path) -> (Store, PathBuf) {
        let cfg_path = dir.join("loom.json");
        let mut server = ServerConfig::blank();
        server.name = "linear".into();
        server.url = Some("http://127.0.0.1:9/mcp".into());
        let cfg = Config {
            servers: vec![server],
            ..Config::default()
        };
        config::save(&cfg_path, &cfg).unwrap();
        let store = Store::open(&dir.join("loom.db")).unwrap();
        store.added("linear", "http://127.0.0.1:9/mcp").unwrap();
        (store, cfg_path)
    }

    #[test]
    fn a_finished_login_lands_in_the_database_and_the_config() {
        let dir = std::env::temp_dir().join(format!("loom-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (store, cfg_path) = fixture(&dir);

        assert_eq!(store.status("linear").unwrap().unwrap().auth, "needed");
        store
            .pending("linear", "client-1", "http://127.0.0.1:9/callback")
            .unwrap();
        assert_eq!(store.status("linear").unwrap().unwrap().auth, "pending");

        store
            .signed_in(
                &cfg_path,
                "linear",
                "access-1",
                Some("refresh-1"),
                Some("read"),
                3,
                Some(1_700_000_000),
                "http://127.0.0.1:9/token",
                Some("client-1"),
            )
            .unwrap();

        let status = store.status("linear").unwrap().unwrap();
        assert_eq!(status.auth, "signed-in");
        assert_eq!(status.tools, Some(3));
        assert!(status.signed_in_at.is_some());
        assert_eq!(status.expires_at, Some(1_700_000_000));
        let grant = store.refresh_grant("linear").unwrap().unwrap();
        assert_eq!(grant.refresh_token, "refresh-1");
        assert_eq!(grant.token_endpoint, "http://127.0.0.1:9/token");

        let cfg = config::load(&cfg_path).unwrap();
        assert_eq!(
            Store::configured_bearer(&cfg, "linear").as_deref(),
            Some("access-1")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `added` writes the row `add-url` leaves, and that row has no client.
    /// Reading it as a `String` is the error that stopped `/login/<name>`.
    #[test]
    fn a_server_that_was_only_added_has_no_client() {
        let dir = std::env::temp_dir().join(format!("loom-store-added-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("loom.db")).unwrap();
        store.added("linear", "http://127.0.0.1:9/mcp").unwrap();

        assert_eq!(store.client("linear").unwrap(), None);
        assert_eq!(store.client("missing").unwrap(), None);

        store
            .pending("linear", "client-1", "http://127.0.0.1:9/callback")
            .unwrap();
        assert_eq!(
            store.client("linear").unwrap(),
            Some((
                "client-1".into(),
                Some("http://127.0.0.1:9/callback".into())
            ))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
