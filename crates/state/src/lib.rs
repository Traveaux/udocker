//! rudocker-state : persistance SQLite (Phase 2 : images + conteneurs).
//! Base : <root>/state.db . Volumes/réseaux complets : Phase 6+.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("sqlite: {0}")]
    Db(String),
    #[error("io: {0}")]
    Io(String),
}

impl From<rusqlite::Error> for StateError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}

impl From<std::io::Error> for StateError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

pub fn db_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join("state.db")
}

/// Ouvre (crée) la base et applique le schéma Phase 2 (images + conteneurs).
pub fn open(root: &std::path::Path) -> Result<Connection, StateError> {
    std::fs::create_dir_all(root)?;
    let conn = Connection::open(db_path(root))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS images (
            reference TEXT PRIMARY KEY,
            registry TEXT NOT NULL,
            repository TEXT NOT NULL,
            tag TEXT NOT NULL,
            manifest_digest TEXT,
            config_digest TEXT NOT NULL,
            layers_json TEXT NOT NULL,
            os TEXT NOT NULL,
            arch TEXT NOT NULL,
            pulled_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS containers (
            id TEXT PRIMARY KEY,
            name TEXT UNIQUE,
            image_reference TEXT NOT NULL,
            backend TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'created',
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS services (
            name TEXT PRIMARY KEY,
            container TEXT NOT NULL,
            config_json TEXT NOT NULL DEFAULT '{}',
            log_path TEXT,
            autostart INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL
        );",
    )?;
    // Colonnes lifecycle Phase 3 (migration idempotente sur bases Phase 2).
    for ddl in [
        "ALTER TABLE containers ADD COLUMN pid INTEGER",
        "ALTER TABLE containers ADD COLUMN exit_code INTEGER",
        "ALTER TABLE containers ADD COLUMN started_at TEXT",
        "ALTER TABLE containers ADD COLUMN log_path TEXT",
        "ALTER TABLE containers ADD COLUMN config_json TEXT NOT NULL DEFAULT '{}'",
        "ALTER TABLE containers ADD COLUMN restart_policy TEXT NOT NULL DEFAULT 'no'",
        "ALTER TABLE services ADD COLUMN max_fds INTEGER",
        "ALTER TABLE services ADD COLUMN restart_after INTEGER",
    ] {
        let _ = conn.execute_batch(ddl); // ignore si colonne déjà là
    }
    Ok(conn)
}

/// Ligne image à insérer (évite les fonctions à N args, clippy-clean).
pub struct ImageRecord<'a> {
    pub reference: &'a str,
    pub registry: &'a str,
    pub repository: &'a str,
    pub tag: &'a str,
    pub manifest_digest: Option<&'a str>,
    pub config_digest: &'a str,
    pub layers_json: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
}

pub fn upsert_image(conn: &Connection, rec: ImageRecord<'_>) -> Result<(), StateError> {
    let now = unix_now();
    conn.execute(
        "INSERT INTO images (reference, registry, repository, tag, manifest_digest, config_digest, layers_json, os, arch, pulled_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(reference) DO UPDATE SET manifest_digest=excluded.manifest_digest, config_digest=excluded.config_digest, layers_json=excluded.layers_json, pulled_at=excluded.pulled_at",
        params![rec.reference, rec.registry, rec.repository, rec.tag, rec.manifest_digest, rec.config_digest, rec.layers_json, rec.os, rec.arch, now],
    )?;
    Ok(())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Conteneurs (Phase 2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRow {
    pub id: String,
    pub name: Option<String>,
    pub image_reference: String,
    pub backend: String,
    pub status: String,
    pub created_at: i64,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub started_at: Option<String>,
    pub log_path: Option<String>,
    pub config_json: String,
    pub restart_policy: String,
}

pub struct NewContainer<'a> {
    pub id: &'a str,
    pub name: Option<&'a str>,
    pub image_reference: &'a str,
    pub backend: &'a str,
}

pub fn insert_container(conn: &Connection, c: NewContainer<'_>) -> Result<(), StateError> {
    conn.execute(
        "INSERT INTO containers (id, name, image_reference, backend, status, created_at)
         VALUES (?1, ?2, ?3, ?4, 'created', ?5)",
        params![c.id, c.name, c.image_reference, c.backend, unix_now()],
    )?;
    Ok(())
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ContainerRow> {
    Ok(ContainerRow {
        id: r.get(0)?,
        name: r.get(1)?,
        image_reference: r.get(2)?,
        backend: r.get(3)?,
        status: r.get(4)?,
        created_at: r.get(5)?,
        pid: r.get(6).unwrap_or(None),
        exit_code: r.get(7).unwrap_or(None),
        started_at: r.get(8).unwrap_or(None),
        log_path: r.get(9).unwrap_or(None),
        config_json: r.get(10).unwrap_or_else(|_| "{}".to_string()),
        restart_policy: r.get(11).unwrap_or_else(|_| "no".to_string()),
    })
}

const SELECT_COLS: &str =
    "id, name, image_reference, backend, status, created_at, pid, exit_code, started_at, log_path, config_json, restart_policy";

pub fn list_containers(conn: &Connection) -> Result<Vec<ContainerRow>, StateError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLS} FROM containers ORDER BY created_at"
    ))?;
    let rows = stmt.query_map([], row_from)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(StateError::from)?);
    }
    Ok(out)
}

/// Résout un conteneur par id exact, préfixe d'id, ou nom.
pub fn resolve_container(
    conn: &Connection,
    ident: &str,
) -> Result<Option<ContainerRow>, StateError> {
    // 1. id exact ou nom exact.
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLS} FROM containers WHERE id = ?1 OR name = ?1 LIMIT 1"
    ))?;
    if let Some(row) = stmt.query_row([ident], row_from).optional()? {
        return Ok(Some(row));
    }
    // 2. préfixe d'id (comme docker).
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLS} FROM containers WHERE id LIKE ?1 ORDER BY created_at LIMIT 2"
    ))?;
    let like = format!("{ident}%");
    let rows: Vec<ContainerRow> = stmt
        .query_map([like], row_from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StateError::from)?;
    if rows.len() == 1 {
        return Ok(Some(rows.into_iter().next().expect("len==1")));
    }
    Ok(None)
}

pub fn remove_container(conn: &Connection, id: &str) -> Result<(), StateError> {
    conn.execute("DELETE FROM containers WHERE id = ?1", [id])?;
    Ok(())
}

pub fn set_container_backend(conn: &Connection, id: &str, backend: &str) -> Result<(), StateError> {
    conn.execute(
        "UPDATE containers SET backend = ?1 WHERE id = ?2",
        params![backend, id],
    )?;
    Ok(())
}

/// Config d'exécution JSON (env, binds, user, workdir, cmd/entrypoint).
pub fn set_container_config(
    conn: &Connection,
    id: &str,
    config_json: &str,
) -> Result<(), StateError> {
    conn.execute(
        "UPDATE containers SET config_json = ?1 WHERE id = ?2",
        params![config_json, id],
    )?;
    Ok(())
}

/// Marque démarré (Phase 3 : process détaché).
pub fn set_running(
    conn: &Connection,
    id: &str,
    pid: u32,
    started_at: &str,
    log_path: &str,
) -> Result<(), StateError> {
    conn.execute(
        "UPDATE containers SET status='running', pid=?1, exit_code=NULL, started_at=?2, log_path=?3 WHERE id=?4",
        params![pid, started_at, log_path, id],
    )?;
    Ok(())
}

/// Marque arrêté avec code de sortie.
pub fn set_exited(conn: &Connection, id: &str, exit_code: i32) -> Result<(), StateError> {
    conn.execute(
        "UPDATE containers SET status='exited', exit_code=?1, pid=NULL WHERE id=?2",
        params![exit_code, id],
    )?;
    Ok(())
}

/// Marque le conteneur comme « devant tourner » sans PID connu.
///
/// Utilisé quand un redémarrage supervisé échoue : le conteneur reste
/// dans l'état `running`, donc le watchdog le considère comme un crash et
/// retente au prochain passage (au lieu de le prendre pour un arrêt
/// explicite de l'utilisateur).
pub fn mark_expected_running(conn: &Connection, id: &str) -> Result<(), StateError> {
    conn.execute(
        "UPDATE containers SET status='running', pid=NULL, exit_code=NULL WHERE id=?1",
        params![id],
    )?;
    Ok(())
}

/// Politique de restart (no|always|unless-stopped|on-failed[:n]).
pub fn set_restart_policy(conn: &Connection, id: &str, policy: &str) -> Result<(), StateError> {
    conn.execute(
        "UPDATE containers SET restart_policy=?1 WHERE id=?2",
        params![policy, id],
    )?;
    Ok(())
}

pub fn delete_image(conn: &Connection, reference: &str) -> Result<(), StateError> {
    conn.execute("DELETE FROM images WHERE reference = ?1", [reference])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Services (superviseur : instances isolées, anti-doublon, autostart)
// ---------------------------------------------------------------------------

/// Définition persistée d'un service (l'état vivant reste dans `containers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRow {
    pub name: String,
    /// Id du conteneur associé (instance isolée = son propre rootfs).
    pub container: String,
    /// ExecConfig sérialisée (cmd, env, binds, workdir, user…).
    pub config_json: String,
    pub log_path: Option<String>,
    pub autostart: bool,
    /// Nombre maximal de descripteurs ouverts toléré (0 = pas de limite).
    ///
    /// Le watchdog redémarre un service vivant qui dépasse ce seuil : un
    /// client qui fuit ses descripteurs reste vivant mais ne fait plus son
    /// travail (le nœud paraît hors ligne alors que le processus tourne).
    pub max_fds: Option<u64>,
    /// Durée de vie maximale avant rafraîchissement (secondes, 0 = jamais).
    ///
    /// Couvre le cas d'un client qui perd sa connexion **sans** fuir de
    /// descripteurs : le watchdog le redémarre à l'échéance même s'il paraît
    /// sain.
    pub restart_after: Option<u64>,
    pub created_at: i64,
}

pub struct NewService<'a> {
    pub name: &'a str,
    pub container: &'a str,
    pub config_json: &'a str,
    pub log_path: Option<&'a str>,
    pub autostart: bool,
    pub max_fds: Option<u64>,
    pub restart_after: Option<u64>,
}

const SERVICE_COLS: &str =
    "name, container, config_json, log_path, autostart, max_fds, restart_after, created_at";

fn service_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ServiceRow> {
    Ok(ServiceRow {
        name: r.get(0)?,
        container: r.get(1)?,
        config_json: r.get(2)?,
        log_path: r.get(3)?,
        autostart: r.get::<_, i64>(4)? != 0,
        max_fds: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
        restart_after: r.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u64),
        created_at: r.get(7)?,
    })
}

/// Crée ou met à jour un service (idempotent sur le nom).
pub fn upsert_service(conn: &Connection, s: NewService<'_>) -> Result<(), StateError> {
    conn.execute(
        "INSERT INTO services (name, container, config_json, log_path, autostart, max_fds, restart_after, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(name) DO UPDATE SET
            container=excluded.container,
            config_json=excluded.config_json,
            log_path=excluded.log_path,
            autostart=excluded.autostart,
            max_fds=excluded.max_fds,
            restart_after=excluded.restart_after",
        params![
            s.name,
            s.container,
            s.config_json,
            s.log_path,
            i64::from(s.autostart),
            s.max_fds.map(|v| v as i64),
            s.restart_after.map(|v| v as i64),
            unix_now()
        ],
    )?;
    Ok(())
}

pub fn list_services(conn: &Connection) -> Result<Vec<ServiceRow>, StateError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SERVICE_COLS} FROM services ORDER BY name"
    ))?;
    let rows = stmt.query_map([], service_from)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(StateError::from)?);
    }
    Ok(out)
}

pub fn get_service(conn: &Connection, name: &str) -> Result<Option<ServiceRow>, StateError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SERVICE_COLS} FROM services WHERE name = ?1"
    ))?;
    Ok(stmt.query_row([name], service_from).optional()?)
}

pub fn remove_service(conn: &Connection, name: &str) -> Result<(), StateError> {
    conn.execute("DELETE FROM services WHERE name = ?1", [name])?;
    Ok(())
}
