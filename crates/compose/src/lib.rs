//! rudocker-compose Phase 7 : parse docker-compose (services, image/build,
//! command, environment, env_file, ports, volumes, depends_on, restart,
//! healthcheck, labels) + ordre depends_on + interpolation $VAR.
//!
//! Non supporté (documenté) : networks/volumes top-level avancés (driver opts),
//! deploy/resources, secrets/configs, profiles, extends, `!reset/!override`.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ComposeError {
    #[error("yaml: {0}")]
    Yaml(String),
    #[error("compose invalide: {0}")]
    Invalid(String),
    #[error("dépendance circulaire: {0}")]
    Cycle(String),
    #[error("io: {0}")]
    Io(String),
}

impl From<std::io::Error> for ComposeError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

// ---------------------------------------------------------------- types

/// Chaîne ou liste (command, env, ports... acceptent les deux formes).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StrOrList {
    Str(String),
    List(Vec<String>),
}

impl StrOrList {
    pub fn as_list(&self) -> Vec<String> {
        match self {
            Self::Str(s) => shell_split(s),
            Self::List(l) => l.clone(),
        }
    }
}

/// Découpe shell naïve (espaces, guillemets simples/doubles).
fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    for c in s.chars() {
        match (c, quote) {
            ('\'', None) => quote = Some('\''),
            ('"', None) => quote = Some('"'),
            (q, Some(open)) if c == q && open == c => quote = None,
            (' ', None) | ('\t', None) => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// depends_on : liste courte ou mapping long (condition ignorée, ordre seul).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependsOn {
    List(Vec<String>),
    Map(BTreeMap<String, serde_yaml::Value>),
}

impl DependsOn {
    pub fn names(&self) -> Vec<String> {
        match self {
            Self::List(l) => l.clone(),
            Self::Map(m) => m.keys().cloned().collect(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealthcheckSpec {
    pub test: Option<StrOrList>,
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub retries: Option<u32>,
    pub start_period: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BuildSpec {
    pub context: Option<String>,
    pub dockerfile: Option<String>,
}

impl<'de> serde::Deserialize<'de> for BuildSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = BuildSpec;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, "string (context) ou mapping build")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<BuildSpec, E> {
                Ok(BuildSpec {
                    context: Some(v.to_string()),
                    dockerfile: None,
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<BuildSpec, A::Error> {
                let m: BTreeMap<String, String> = serde::Deserialize::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(BuildSpec {
                    context: m.get("context").cloned(),
                    dockerfile: m.get("dockerfile").cloned(),
                })
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ComposeService {
    pub image: Option<String>,
    pub build: Option<BuildSpec>,
    pub command: Option<StrOrList>,
    pub entrypoint: Option<StrOrList>,
    pub environment: Option<EnvBlock>,
    pub env_file: Option<StrOrList>,
    pub ports: Option<Vec<String>>,
    pub volumes: Option<Vec<String>>,
    pub depends_on: Option<DependsOn>,
    pub restart: Option<String>,
    pub healthcheck: Option<HealthcheckSpec>,
    pub labels: Option<EnvBlock>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
}

/// environment/labels : mapping OU liste KEY=VAL.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvBlock {
    Map(BTreeMap<String, Option<String>>),
    List(Vec<String>),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ComposeFile {
    pub version: Option<String>,
    pub services: BTreeMap<String, ComposeService>,
    pub name: Option<String>,
}

// ---------------------------------------------------------------- parse

/// Parse un fichier compose (interpolation $VAR via `vars`, `.env` chargé par le caller).
pub fn parse_file(
    path: &std::path::Path,
    vars: &HashMap<String, String>,
) -> Result<ComposeFile, ComposeError> {
    let text = std::fs::read_to_string(path)?;
    parse_str(&interpolate(&text, vars))
}

pub fn parse_str(text: &str) -> Result<ComposeFile, ComposeError> {
    let mut file: ComposeFile =
        serde_yaml::from_str(text).map_err(|e| ComposeError::Yaml(e.to_string()))?;
    if file.services.is_empty() {
        return Err(ComposeError::Invalid("aucun service".to_string()));
    }
    // Normalise les noms (compose exige [a-z0-9_-], on ne fait que vérifier le vide).
    for name in file.services.keys() {
        if name.is_empty() {
            return Err(ComposeError::Invalid("nom de service vide".to_string()));
        }
    }
    // `name:` top-level ignoré sauf via --project-name (géré CLI).
    let _ = file.name.take();
    Ok(file)
}

/// Interpolation $VAR / ${VAR} / ${VAR:-défaut} (compose de base, sans $$ → $ ici : géré).
pub fn interpolate(text: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('$') => {
                it.next();
                out.push('$');
            }
            Some('{') => {
                it.next();
                let mut expr = String::new();
                for ch in it.by_ref() {
                    if ch == '}' {
                        break;
                    }
                    expr.push(ch);
                }
                // ${VAR} et ${VAR:-défaut}.
                let (name, def) = match expr.split_once(":-") {
                    Some((n, d)) => (n, Some(d)),
                    None => (expr.as_str(), None),
                };
                if let Some(v) = vars.get(name) {
                    out.push_str(v);
                } else if let Some(d) = def {
                    out.push_str(d);
                }
            }
            Some(c) if c.is_alphanumeric() || *c == '_' => {
                let mut name = String::new();
                while let Some(c) = it.peek() {
                    if c.is_alphanumeric() || *c == '_' {
                        name.push(*c);
                        it.next();
                    } else {
                        break;
                    }
                }
                out.push_str(vars.get(&name).map(String::as_str).unwrap_or(""));
            }
            _ => out.push('$'),
        }
    }
    out
}

/// Charge un fichier `.env` / `env_file` (lignes KEY=VAL, `#` commentaires).
pub fn load_env_file(path: &std::path::Path) -> Result<HashMap<String, String>, ComposeError> {
    let text = std::fs::read_to_string(path)?;
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
            out.insert(k.trim().to_string(), v);
        }
    }
    Ok(out)
}

/// Résout environment: (fichier .env projet + env_file service + bloc),
/// priorité : bloc > env_file > .env.
pub fn resolve_env(
    svc: &ComposeService,
    compose_dir: &std::path::Path,
    project_vars: &HashMap<String, String>,
) -> Result<Vec<String>, ComposeError> {
    let mut map: HashMap<String, String> = project_vars.clone();
    if let Some(files) = &svc.env_file {
        for f in files.as_list() {
            let p = compose_dir.join(&f);
            for (k, v) in load_env_file(&p)? {
                map.entry(k).or_insert(v);
            }
        }
    }
    // Bloc environment : Map (None = depuis l'hôte/projet) ou List KEY[=VAL].
    let mut ordered: Vec<(String, Option<String>)> = Vec::new();
    if let Some(block) = &svc.environment {
        match block {
            EnvBlock::Map(m) => {
                for (k, v) in m {
                    ordered.push((k.clone(), v.clone()));
                }
            }
            EnvBlock::List(l) => {
                for e in l {
                    match e.split_once('=') {
                        Some((k, v)) => ordered.push((k.to_string(), Some(v.to_string()))),
                        None => ordered.push((e.clone(), None)),
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for (k, v) in ordered {
        match v {
            Some(val) => {
                map.insert(k.clone(), val.clone());
                out.push(format!("{k}={val}"));
            }
            None => {
                // Depuis projet/hôte, sinon chaîne vide (comportement compose).
                let val = map
                    .get(&k)
                    .cloned()
                    .or_else(|| std::env::var(&k).ok())
                    .unwrap_or_default();
                out.push(format!("{k}={val}"));
            }
        }
    }
    // Variables du projet non surchargées : aussi exportées (pratique rudocker).
    for (k, v) in &map {
        if !out.iter().any(|e| e.starts_with(&format!("{k}="))) {
            out.push(format!("{k}={v}"));
        }
    }
    Ok(out)
}

/// Ordre de démarrage topologique (depends_on). Erreur si cycle ou réf inconnue.
pub fn start_order(file: &ComposeFile) -> Result<Vec<String>, ComposeError> {
    let mut order = Vec::new();
    let mut state: HashMap<&str, u8> = HashMap::new(); // 0=hors pile,1=en pile,2=fait
    fn visit<'a>(
        name: &'a str,
        file: &'a ComposeFile,
        state: &mut HashMap<&'a str, u8>,
        order: &mut Vec<String>,
    ) -> Result<(), ComposeError> {
        match state.get(name) {
            Some(1) => return Err(ComposeError::Cycle(name.to_string())),
            Some(2) => return Ok(()),
            _ => {}
        }
        let svc = file
            .services
            .get(name)
            .ok_or_else(|| ComposeError::Invalid(format!("service inconnu '{name}'")))?;
        state.insert(name, 1);
        if let Some(deps) = &svc.depends_on {
            for d in deps.names() {
                let key: &'a str = file
                    .services
                    .get_key_value(&d)
                    .map(|(k, _)| k.as_str())
                    .ok_or_else(|| {
                        ComposeError::Invalid(format!("'{name}' dépend de '{d}' inconnu"))
                    })?;
                visit(key, file, state, order)?;
            }
        }
        state.insert(name, 2);
        order.push(name.to_string());
        Ok(())
    }
    let mut names: Vec<&str> = file.services.keys().map(String::as_str).collect();
    names.sort();
    for n in names {
        visit(n, file, &mut state, &mut order)?;
    }
    Ok(order)
}

/// Labels compose standards (lus par Portainer/Dockge).
pub fn standard_labels(project: &str, service: &str, number: u32) -> BTreeMap<String, String> {
    [
        ("com.docker.compose.project", project.to_string()),
        ("com.docker.compose.service", service.to_string()),
        ("com.docker.compose.container-number", number.to_string()),
        ("com.docker.compose.oneoff", "False".to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_formes_mixtes() {
        let f = parse_str(
            r#"
services:
  web:
    image: busybox
    command: "echo hi"
    environment:
      - A=1
      - B
    ports: ["8099:80"]
    depends_on: [db]
    restart: unless-stopped
    labels:
      com.exemple.x: "1"
  db:
    image: busybox
    environment:
      C: "3"
"#,
        )
        .unwrap();
        assert_eq!(f.services.len(), 2);
        assert_eq!(
            start_order(&f).unwrap(),
            vec!["db".to_string(), "web".to_string()]
        );
    }

    #[test]
    fn cycle_detecte() {
        let f = parse_str(
            "services:\n  a:\n    image: busybox\n    depends_on: [b]\n  b:\n    image: busybox\n    depends_on: [a]\n",
        )
        .unwrap();
        assert!(matches!(start_order(&f), Err(ComposeError::Cycle(_))));
    }

    #[test]
    fn interpolation() {
        let vars: HashMap<String, String> = [("TAG".to_string(), "39".to_string())]
            .into_iter()
            .collect();
        assert_eq!(
            interpolate("img:${TAG} $TAG ${ABSENT:-d}", &vars),
            "img:39 39 d"
        );
    }
}
