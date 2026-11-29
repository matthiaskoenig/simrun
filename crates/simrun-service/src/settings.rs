//! The settings of the service, `ServiceSettings` of `simrun.service.app`, read
//! from the YAML file named by `SIMRUN_CONFIG`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use simrun_core::config::ClusterConfig;

/// The variable which names the YAML file of the settings.
pub const CONFIG_ENV: &str = "SIMRUN_CONFIG";

fn poll_s() -> f64 {
    5.0
}
fn events_poll_s() -> f64 {
    0.5
}
fn events_max_s() -> f64 {
    300.0
}
fn python() -> String {
    "3.14".to_owned()
}
fn max_upload_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}

/// The settings of the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSettings {
    /// Root of the run store.
    pub store: PathBuf,
    /// SQLite file of the resource observations and the index of the runs.
    pub db: PathBuf,
    /// YAML file of the tokens, see [`crate::auth::load_tokens`].
    pub tokens: PathBuf,
    /// The person who owns the cluster; their runs have the top priority.
    pub owner: String,
    /// The cluster.
    pub cluster: ClusterConfig,
    /// Seconds between two reconciliations of the controller when no change of
    /// the backend woke it before.
    #[serde(default = "poll_s")]
    pub poll_s: f64,
    /// Seconds between two checks of an event stream.
    #[serde(default = "events_poll_s")]
    pub events_poll_s: f64,
    /// Seconds after which an event stream ends and the client reconnects.
    #[serde(default = "events_max_s")]
    pub events_max_s: f64,
    /// Image of a run whose model has no `pyproject.toml`.
    #[serde(default)]
    pub default_image: Option<String>,
    /// The simrun wheel the images of the environments install.
    #[serde(default)]
    pub simrun_wheel: Option<PathBuf>,
    /// The wheel `simrun-bin` of the same simrun, the Rust binaries of the harness
    /// (`simrun-worker`, `simrun-merge`, `simrun-exec`), which the images of the
    /// environments install with `simrun_wheel`.
    #[serde(default)]
    pub simrun_bin_wheel: Option<PathBuf>,
    /// The image of the registry with the two wheels in `/opt/simrun/` (the image
    /// of the service, `deploy/service/Dockerfile`), which a build of an image of
    /// an environment copies them from: its build context is a `ConfigMap` of at
    /// most 1 MB, which the wheels exceed.
    #[serde(default)]
    pub harness_image: Option<String>,
    /// Python version of the images.
    #[serde(default = "python")]
    pub python: String,
    /// The pinned versions of the build backends of the environments, the file of
    /// simrun ([`crate::environment::BUILD_CONSTRAINTS`]) by default.
    #[serde(default)]
    pub build_constraints: Option<PathBuf>,
    /// `module:callable` returning the backend, for the python service.
    #[serde(default)]
    pub backend: Option<String>,
    /// Directory of the built web app, served at `/ui/` without a token; None
    /// serves none.
    #[serde(default)]
    pub web: Option<PathBuf>,
    /// The largest body of an upload of a snapshot; a larger one is refused
    /// with 413.
    #[serde(default = "max_upload_bytes")]
    pub max_upload_bytes: u64,
}

impl ServiceSettings {
    /// Settings with the defaults of every optional field.
    pub fn new(
        store: PathBuf,
        db: PathBuf,
        tokens: PathBuf,
        owner: &str,
        cluster: ClusterConfig,
    ) -> Self {
        Self {
            store,
            db,
            tokens,
            owner: owner.to_owned(),
            cluster,
            poll_s: poll_s(),
            events_poll_s: events_poll_s(),
            events_max_s: events_max_s(),
            default_image: None,
            simrun_wheel: None,
            simrun_bin_wheel: None,
            harness_image: None,
            python: python(),
            build_constraints: None,
            backend: None,
            web: None,
            max_upload_bytes: max_upload_bytes(),
        }
    }

    /// Read the settings of a YAML file, as `yaml.safe_load` reads it.
    ///
    /// # Errors
    ///
    /// The file cannot be read or holds no settings.
    pub fn load(path: &Path) -> Result<Self, String> {
        let at = |m: &dyn std::fmt::Display| format!("{}: {m}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| at(&e))?;
        let value = simrun_core::yaml::safe_load(&text).map_err(|e| at(&e))?;
        serde_json::from_value(value.to_json()).map_err(|e| at(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_of_a_yaml_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.yaml");
        std::fs::write(&path, "store: /s\ndb: /d.sqlite\ntokens: /t.yaml\nowner: mk\ncluster: {registry: local}\npoll_s: 0.5\n").unwrap();
        let settings = ServiceSettings::load(&path).unwrap();
        assert_eq!(settings.poll_s, 0.5);
        assert_eq!(settings.events_max_s, 300.0);
        assert_eq!(settings.cluster.registry, "local");
        assert_eq!(settings.max_upload_bytes, 2 << 30);
        assert_eq!(settings.simrun_bin_wheel, None);
        assert_eq!(settings.harness_image, None);
        assert!(ServiceSettings::load(&dir.path().join("none.yaml")).is_err());
    }
}
