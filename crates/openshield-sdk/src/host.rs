//! Host-facing context passed into module CLI commands and HTTP routes.

use std::path::PathBuf;

use crate::config::ModulesConfig;

/// What a module needs from the running OpenShield process.
///
/// Kept small on purpose: a database path, the `[modules]` table, and an
/// optional config directory (embedded/Android hosts have no XDG dirs).
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleHost {
    pub memory_db_path: PathBuf,
    pub modules: ModulesConfig,
    pub config_dir: Option<PathBuf>,
    /// `(model_name, cost_per_1k_input, cost_per_1k_output)` from the host
    /// config, used to label replay cost estimates.
    pub model_cost_rates: Vec<(String, f64, f64)>,
}

impl ModuleHost {
    /// Build a host context from the pieces the OpenShield config already
    /// has.
    pub fn new(
        memory_db_path: PathBuf,
        modules: ModulesConfig,
        config_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            memory_db_path,
            modules,
            config_dir,
            model_cost_rates: Vec::new(),
        }
    }

    /// Attach per-model token cost rates from the host config.
    pub fn with_model_cost_rates(mut self, rates: Vec<(String, f64, f64)>) -> Self {
        self.model_cost_rates = rates;
        self
    }

    /// Look up per-1k input/output rates for a model name, if the host
    /// provided them.
    pub fn cost_rates_for(&self, model: &str) -> Option<(f64, f64)> {
        self.model_cost_rates
            .iter()
            .find(|(name, _, _)| name == model)
            .map(|(_, inp, out)| (*inp, *out))
    }

    /// Runtime switch for the replay module.
    pub fn replay_enabled(&self) -> bool {
        self.modules.replay.is_enabled()
    }

    /// Runtime switch for the eval module.
    pub fn eval_enabled(&self) -> bool {
        self.modules.eval.is_enabled()
    }

    /// Runtime switch for the armory module.
    pub fn armory_enabled(&self) -> bool {
        self.modules.armory.is_enabled()
    }

    /// Runtime switch for the guard module.
    pub fn guard_enabled(&self) -> bool {
        self.modules.guard.is_enabled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_host_reports_default_enables() {
        let host = ModuleHost::new(
            PathBuf::from("/tmp/memory.db"),
            ModulesConfig::default(),
            None,
        );
        assert!(host.replay_enabled());
        assert!(host.eval_enabled());
        assert!(host.armory_enabled());
        assert!(host.guard_enabled());
    }

    #[test]
    fn runtime_switches_map_to_their_own_modules() {
        let mut host = ModuleHost::new(PathBuf::from("memory.db"), ModulesConfig::default(), None);
        host.modules.replay.enabled = false;
        assert!(!host.replay_enabled());
        assert!(host.eval_enabled() && host.armory_enabled() && host.guard_enabled());
        host.modules.replay.enabled = true;
        host.modules.eval.enabled = false;
        assert!(host.replay_enabled());
        assert!(!host.eval_enabled());
        assert!(host.armory_enabled() && host.guard_enabled());
        host.modules.eval.enabled = true;
        host.modules.armory.enabled = false;
        assert!(!host.armory_enabled());
        assert!(host.replay_enabled() && host.eval_enabled() && host.guard_enabled());
        host.modules.armory.enabled = true;
        host.modules.guard.enabled = false;
        assert!(!host.guard_enabled());
        assert!(host.replay_enabled() && host.eval_enabled() && host.armory_enabled());
    }

    #[test]
    fn model_rates_are_exact_matches_and_can_be_replaced() {
        let host = ModuleHost::new(
            PathBuf::from("memory.db"),
            ModulesConfig::default(),
            Some(PathBuf::from("config")),
        )
        .with_model_cost_rates(vec![
            ("model-a".into(), 0.1, 0.2),
            ("model-a".into(), 0.3, 0.4),
        ]);
        assert_eq!(host.cost_rates_for("model-a"), Some((0.1, 0.2)));
        assert_eq!(host.cost_rates_for("Model-A"), None);
        assert_eq!(host.cost_rates_for("model"), None);

        let host = host.with_model_cost_rates(vec![("model-b".into(), 1.0, 2.0)]);
        assert_eq!(host.cost_rates_for("model-a"), None);
        assert_eq!(host.cost_rates_for("model-b"), Some((1.0, 2.0)));
        assert_eq!(host.config_dir, Some(PathBuf::from("config")));
    }
}
