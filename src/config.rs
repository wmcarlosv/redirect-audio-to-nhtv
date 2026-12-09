use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Configuración no sensible. La contraseña del administrador y los tokens de
/// sesión/ingesta nunca se escriben aquí: solo viven en memoria.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub email: String,
    pub last_app: Option<String>,
    pub last_transmission_id: Option<i64>,
}

fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("nhtv-audio-redirect").join("config.json"))
}

pub fn load() -> Config {
    let Some(path) = config_path() else {
        return Config::default();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return Config::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save(config: &Config) -> Result<()> {
    let path = config_path().context("No hay directorio de configuración disponible")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("No se pudo crear {}", parent.display()))?;
    }
    let json =
        serde_json::to_vec_pretty(config).context("No se pudo serializar la configuración")?;
    fs::write(&path, json).with_context(|| format!("No se pudo escribir {}", path.display()))?;
    Ok(())
}
