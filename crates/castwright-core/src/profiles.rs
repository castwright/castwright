// SPDX-License-Identifier: AGPL-3.0-or-later
//! Rig profiles: one config, several rigs. A `[[profile]]` names a rig (BENCH, a test rig),
//! and sources, scenes and destinations say which profiles they belong to with
//! `profiles = ["bench"]`. Anything without `profiles` is shared by all of them.
//!
//! The engine runs [`Config::running`]: the active profile's view of the config, with every
//! other profile's sources, scenes and destinations left out, so nothing of one profile runs
//! or streams while another is active. Switching is the `switch-profile` edit, so it goes
//! through the same live path as every other edit.

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::Id;

/// One rig profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: Id,
    pub name: String,
    /// The scene on program when this profile becomes active. Default: the config's
    /// `program_scene` if this profile has it, else its first scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_scene: Option<Id>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Profile {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: Id::new(id),
            name: name.into(),
            program_scene: None,
            extra: toml::Table::new(),
        }
    }
}

/// Whether something tagged `tags` belongs to `profile`: untagged things belong to all.
pub fn belongs(tags: &[Id], profile: &Id) -> bool {
    tags.is_empty() || tags.contains(profile)
}

impl Config {
    pub fn profile(&self, id: &Id) -> Option<&Profile> {
        self.profiles.iter().find(|p| &p.id == id)
    }

    /// The active profile: `active_profile`, else the first. `None` when there are none.
    pub fn active(&self) -> Option<&Profile> {
        match &self.active_profile {
            Some(id) => self.profile(id),
            None => self.profiles.first(),
        }
    }

    /// `profile`'s view of the config: only its own and shared sources, scenes and
    /// destinations, with its start scene. Everything else is as it is.
    pub fn for_profile(&self, profile: &Profile) -> Config {
        let mut c = self.clone();
        let id = &profile.id;
        c.sources.retain(|s| belongs(&s.profiles, id));
        c.scenes.retain(|s| belongs(&s.profiles, id));
        c.outputs.retain(|o| belongs(&o.profiles, id));
        c.buses.retain(|b| belongs(&b.profiles, id));
        let has = |s: &Option<Id>| s.as_ref().filter(|s| c.scene(s).is_some()).cloned();
        c.program_scene = has(&profile.program_scene).or_else(|| has(&self.program_scene));
        c.active_profile = Some(id.clone());
        c
    }

    /// What the engine runs: the active profile's view, or the whole config when it has no
    /// profiles.
    pub fn running(&self) -> Config {
        match self.active() {
            Some(p) => self.for_profile(p),
            None => self.clone(),
        }
    }
}
