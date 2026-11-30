//! Working copy of the connection profiles while the connection manager is open.
//! Nothing is written until the user saves. UI-independent.

use crate::config::{self, Config};

pub struct Manager {
    /// (name when the dialog opened - `None` for new profiles, edited profile)
    pub items: Vec<(Option<String>, Config)>,
    pub sel: usize,
    pub error: Option<String>,
    /// set by the button pressed: connect to the selected profile after saving
    pub connect: bool,
}

/// What saving the manager means for the active connection.
#[derive(Debug, PartialEq)]
pub enum AfterSave {
    /// Nothing to do (no active connection, or unchanged)
    Keep,
    /// Only the active profile's name changed
    Renamed(String),
    /// The active profile was deleted
    Disconnect,
    /// Connect to this profile (requested, or the active profile's settings changed)
    Connect(Config),
}

impl Manager {
    /// Open on the store's profiles, selecting `select` if present.
    pub fn new(connections: &[Config], select: &str) -> Self {
        let mut items: Vec<(Option<String>, Config)> =
            connections.iter().map(|c| (Some(c.name.clone()), c.clone())).collect();
        if items.is_empty() {
            items.push((None, Config::new_named("New connection")));
        }
        let sel = items.iter().position(|(_, c)| c.name == select).unwrap_or(0);
        Self { items, sel, error: None, connect: false }
    }

    pub fn selected(&self) -> &Config {
        &self.items[self.sel].1
    }

    pub fn selected_mut(&mut self) -> &mut Config {
        &mut self.items[self.sel].1
    }

    pub fn add_new(&mut self) {
        let name = (1..)
            .map(|n| if n == 1 { "New connection".to_string() } else { format!("New connection {n}") })
            .find(|candidate| !self.items.iter().any(|(_, c)| &c.name == candidate))
            .expect("unbounded range");
        self.push(Config::new_named(name));
    }

    pub fn duplicate(&mut self) {
        let mut c = self.selected().clone();
        c.name = format!("{} copy", c.name.trim());
        self.push(c);
    }

    pub fn remove_selected(&mut self) {
        self.items.remove(self.sel);
        if self.items.is_empty() {
            self.items.push((None, Config::new_named("New connection")));
        }
        self.sel = self.sel.min(self.items.len() - 1);
        self.error = None;
    }

    fn push(&mut self, c: Config) {
        self.items.push((None, c));
        self.sel = self.items.len() - 1;
        self.error = None;
    }

    /// Trim names and validate. On error, `self.error` is set and the dialog stays open.
    pub fn validate(&mut self) -> Result<Vec<Config>, String> {
        for (_, c) in &mut self.items {
            c.name = c.name.trim().to_string();
            c.buckets.retain(|b| !b.name.trim().is_empty());
            for b in &mut c.buckets {
                b.name = b.name.trim().to_string();
                b.alias = b.alias.trim().to_string();
                b.description = b.description.trim().to_string();
            }
        }
        let list: Vec<Config> = self.items.iter().map(|(_, c)| c.clone()).collect();
        let res = match config::validate_names(&list) {
            Err(e) => Err(e),
            Ok(()) if self.connect && !list[self.sel].is_complete() => {
                Err("Endpoint URL, access key and secret key are required to connect.".into())
            }
            Ok(()) => Ok(list),
        };
        self.error = res.as_ref().err().cloned();
        res
    }

    /// The edited profile that was called `old` when the dialog opened (`None` if deleted).
    pub fn renamed(&self, old: &str) -> Option<Config> {
        self.items.iter().find(|(o, _)| o.as_deref() == Some(old)).map(|(_, c)| c.clone())
    }

    /// Decide what happens to the active connection `active` (empty name = disconnected).
    pub fn after_save(&self, active: &Config) -> AfterSave {
        if self.connect {
            return AfterSave::Connect(self.selected().clone());
        }
        if active.name.is_empty() {
            return AfterSave::Keep;
        }
        match self.renamed(&active.name) {
            None => AfterSave::Disconnect,
            // settings changed: reconnect; a rename alone does not need it
            Some(c) if Config { name: c.name.clone(), ..active.clone() } != c => AfterSave::Connect(c),
            Some(c) if c.name != active.name => AfterSave::Renamed(c.name),
            Some(_) => AfterSave::Keep,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BucketDef;

    fn cfg(name: &str) -> Config {
        Config { url: "http://x".into(), access_key: "a".into(), secret_key: "s".into(), ..Config::new_named(name) }
    }

    #[test]
    fn opens_with_placeholder_and_selection() {
        let m = Manager::new(&[], "");
        assert_eq!((m.items.len(), m.selected().name.as_str()), (1, "New connection"));
        let m = Manager::new(&[cfg("a"), cfg("b")], "b");
        assert_eq!(m.sel, 1);
        let m = Manager::new(&[cfg("a")], "missing");
        assert_eq!(m.sel, 0);
    }

    #[test]
    fn add_duplicate_remove() {
        let mut m = Manager::new(&[cfg("New connection")], "");
        m.add_new();
        assert_eq!(m.selected().name, "New connection 2");
        m.duplicate();
        assert_eq!((m.sel, m.selected().name.as_str()), (2, "New connection 2 copy"));
        m.remove_selected();
        assert_eq!(m.sel, 1);
        m.remove_selected();
        m.remove_selected();
        assert_eq!((m.items.len(), m.items[0].0.is_none()), (1, true));
    }

    #[test]
    fn validate_trims_and_checks_connect() {
        let mut m = Manager::new(&[cfg("a")], "a");
        m.selected_mut().name = "  b ".into();
        m.selected_mut().buckets = vec![BucketDef::named(" x "), BucketDef::named("  ")];
        let saved = m.validate().unwrap();
        assert_eq!(saved[0].name, "b");
        assert_eq!(saved[0].buckets, vec![BucketDef::named("x")]);

        m.selected_mut().url.clear();
        assert!(m.validate().is_ok()); // saving incomplete profiles is fine
        m.connect = true;
        assert!(m.validate().is_err());
        assert!(m.error.is_some());
    }

    #[test]
    fn after_save_decisions() {
        let active = cfg("a");
        let mut m = Manager::new(&[cfg("a"), cfg("b")], "a");
        assert_eq!(m.after_save(&active), AfterSave::Keep);
        assert_eq!(m.after_save(&Config::default()), AfterSave::Keep);

        m.selected_mut().name = "renamed".into();
        assert_eq!(m.after_save(&active), AfterSave::Renamed("renamed".into()));

        m.selected_mut().region = "eu".into();
        assert!(matches!(m.after_save(&active), AfterSave::Connect(c) if c.name == "renamed"));

        m.remove_selected();
        assert_eq!(m.after_save(&active), AfterSave::Disconnect);

        m.connect = true;
        assert!(matches!(m.after_save(&active), AfterSave::Connect(c) if c.name == "b"));
    }
}
