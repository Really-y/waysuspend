//! Configuration file (INI / GKeyFile syntax, compatible with waysuspend 1.x/2.x).

use std::path::{Path, PathBuf};

use regex::Regex;

use crate::window::Window;

pub const DEFAULT_SECTION: &str = "Default";

const VALID_KEYS: &[&str] = &[
    "only_on_battery",
    "auto_suspend_on_battery",
    "send_signals",
    "suspend_subtree_pattern",
    "downclock_on_battery",
    "suspend_delay",
    "resume_every",
    "resume_for",
    "match_wm_class_contains",
    "match_wm_class_group_contains",
    "match_wm_name_contains",
    "match_app_id_contains",
    "exec_suspend",
    "exec_resume",
    "game_mode",
    "game_power_profile",
];

/// A matching rule (one config section).
#[derive(Clone, Debug)]
pub struct Rule {
    pub name: String,

    pub needle_wm_name: Option<String>,
    pub needle_wm_class: Option<String>,
    pub needle_wm_class_group: Option<String>,
    /// Lower-cased; matched case-insensitively against app_id or WM_CLASS.
    pub needle_app_id: Option<String>,

    pub exec_suspend: Option<String>,
    pub exec_resume: Option<String>,

    pub subtree_pattern: Option<String>,
    pub subtree_regex: Option<Regex>,

    pub delay: u16,
    pub resume_every: u16,
    pub resume_for: u16,

    pub send_signals: bool,
    pub only_on_battery: bool,
    pub auto_on_battery: bool,

    pub downclock_on_battery: u8,

    /// Matching windows are games: while one is focused, all other managed
    /// apps are frozen immediately and without periodic wake-ups.
    pub game_mode: bool,
    /// Power profile (power-profiles-daemon) to use while this game is focused.
    pub game_power_profile: Option<String>,
}

impl Default for Rule {
    fn default() -> Self {
        Rule {
            name: String::new(),
            needle_wm_name: None,
            needle_wm_class: None,
            needle_wm_class_group: None,
            needle_app_id: None,
            exec_suspend: None,
            exec_resume: None,
            subtree_pattern: None,
            subtree_regex: None,
            delay: 10,
            resume_every: 50,
            resume_for: 5,
            send_signals: true,
            only_on_battery: true,
            auto_on_battery: true,
            downclock_on_battery: 0,
            game_mode: false,
            game_power_profile: None,
        }
    }
}

fn contains(haystack: &Option<String>, needle: &Option<String>) -> bool {
    match (needle, haystack) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(n), Some(h)) => h.contains(n.as_str()),
    }
}

fn icontains(haystack: &Option<String>, needle: &str) -> bool {
    haystack
        .as_deref()
        .is_some_and(|h| h.to_ascii_lowercase().contains(needle))
}

impl Rule {
    pub fn matches(&self, w: &Window) -> bool {
        if !contains(&w.wm_class_group, &self.needle_wm_class_group)
            || !contains(&w.wm_class, &self.needle_wm_class)
            || !contains(&w.title, &self.needle_wm_name)
        {
            return false;
        }
        // match_app_id_contains is the portable needle: it works for native
        // Wayland windows (app_id) as well as X11/XWayland ones (WM_CLASS).
        if let Some(needle) = &self.needle_app_id {
            if !icontains(&w.app_id, needle)
                && !icontains(&w.wm_class, needle)
                && !icontains(&w.wm_class_group, needle)
            {
                return false;
            }
        }
        true
    }

    fn has_needle(&self) -> bool {
        self.needle_wm_name.is_some()
            || self.needle_wm_class.is_some()
            || self.needle_wm_class_group.is_some()
            || self.needle_app_id.is_some()
    }
}

pub struct Rules(pub Vec<Rule>);

impl Rules {
    pub fn for_window(&self, w: &Window) -> Option<usize> {
        self.0.iter().position(|r| r.matches(w))
    }

    pub fn any_downclocks(&self) -> bool {
        self.0.iter().any(|r| r.downclock_on_battery > 0)
    }
}

/// Parsed key file: ordered groups, each a key -> raw value map.
struct KeyFile {
    groups: Vec<(String, Vec<(String, String)>)>,
}

impl KeyFile {
    fn parse(text: &str) -> Result<KeyFile, String> {
        let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                let name = rest
                    .trim_end()
                    .strip_suffix(']')
                    .ok_or_else(|| format!("line {}: invalid group header", n + 1))?;
                if !groups.iter().any(|(g, _)| g == name) {
                    groups.push((name.to_owned(), Vec::new()));
                }
                // Repeated groups merge, as in GKeyFile
                let idx = groups.iter().position(|(g, _)| g == name).unwrap();
                let group = groups.remove(idx);
                groups.push(group);
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| format!("line {}: expected key = value", n + 1))?;
            let Some((_, entries)) = groups.last_mut() else {
                return Err(format!("line {}: key outside of any [group]", n + 1));
            };
            let key = key.trim().to_owned();
            let value = value.trim().to_owned();
            entries.retain(|(k, _)| *k != key);
            entries.push((key, value));
        }
        Ok(KeyFile { groups })
    }

    fn group(&self, name: &str) -> Option<&Vec<(String, String)>> {
        self.groups.iter().find(|(g, _)| g == name).map(|(_, e)| e)
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

/// Apply a section's keys onto `rule`; returns error messages.
fn read_section(section: &str, entries: &[(String, String)], rule: &mut Rule) -> Vec<String> {
    let mut errors = Vec::new();
    let bad = |key: &str, value: &str| {
        format!(
            "Error parsing config: Key file contains key \u{201c}{key}\u{201d} which has a value \
             that cannot be interpreted: \u{201c}{value}\u{201d} (section '{section}')"
        )
    };
    let int = |value: &str| value.trim().parse::<i64>().ok();

    for (key, value) in entries {
        let v = value.as_str();
        match key.as_str() {
            "only_on_battery" => match parse_bool(v) {
                Some(b) => rule.only_on_battery = b,
                None => errors.push(bad(key, v)),
            },
            "auto_suspend_on_battery" => match parse_bool(v) {
                Some(b) => rule.auto_on_battery = b,
                None => errors.push(bad(key, v)),
            },
            "send_signals" => match parse_bool(v) {
                Some(b) => rule.send_signals = b,
                None => errors.push(bad(key, v)),
            },
            "suspend_delay" => match int(v) {
                Some(n) => rule.delay = n.clamp(1, u16::MAX as i64) as u16,
                None => errors.push(bad(key, v)),
            },
            "resume_every" => match int(v) {
                Some(n) => {
                    rule.resume_every = if n == 0 {
                        0
                    } else {
                        n.clamp(1, u16::MAX as i64) as u16
                    }
                }
                None => errors.push(bad(key, v)),
            },
            "resume_for" => match int(v) {
                Some(n) => rule.resume_for = n.clamp(1, u16::MAX as i64) as u16,
                None => errors.push(bad(key, v)),
            },
            "downclock_on_battery" => match int(v) {
                Some(n) => rule.downclock_on_battery = n.clamp(0, 9) as u8,
                None => errors.push(bad(key, v)),
            },
            "game_mode" => match parse_bool(v) {
                Some(b) => rule.game_mode = b,
                None => errors.push(bad(key, v)),
            },
            "game_power_profile" => rule.game_power_profile = non_empty(v),
            "match_wm_class_contains" => rule.needle_wm_class = non_empty(v),
            "match_wm_class_group_contains" => rule.needle_wm_class_group = non_empty(v),
            "match_wm_name_contains" => rule.needle_wm_name = non_empty(v),
            "match_app_id_contains" => rule.needle_app_id = non_empty(&v.to_ascii_lowercase()),
            "exec_suspend" => rule.exec_suspend = non_empty(v),
            "exec_resume" => rule.exec_resume = non_empty(v),
            "suspend_subtree_pattern" => {
                rule.subtree_pattern = non_empty(v);
                rule.subtree_regex = None;
                if let Some(p) = &rule.subtree_pattern {
                    match Regex::new(p) {
                        Ok(re) => rule.subtree_regex = Some(re),
                        Err(e) => errors.push(format!(
                            "Invalid suspend_subtree_pattern in section '{section}': {e}"
                        )),
                    }
                }
            }
            _ => errors.push(format!("Invalid key in section '{section}': {key}")),
        }
    }
    debug_assert!(VALID_KEYS.len() == 16);

    if section != DEFAULT_SECTION && !rule.has_needle() {
        errors.push(format!("Invalid rule '{section}' matches all windows"));
    }
    errors
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    let path = base.join("waysuspend.conf");
    // Migrating from xsuspender: its configuration format is compatible
    let legacy = base.join("xsuspender.conf");
    if !path.exists() && legacy.exists() {
        return legacy;
    }
    path
}

/// Parse rules from text. Returns rules and any error messages.
pub fn parse_str(text: &str) -> (Rules, Vec<String>) {
    let kf = match KeyFile::parse(text) {
        Ok(kf) => kf,
        Err(e) => {
            return (
                Rules(Vec::new()),
                vec![format!("Error parsing config: {e}")],
            )
        }
    };
    let mut errors = Vec::new();
    let mut defaults = Rule::default();
    if let Some(entries) = kf.group(DEFAULT_SECTION) {
        errors.extend(read_section(DEFAULT_SECTION, entries, &mut defaults));
    }
    let mut rules = Vec::new();
    for (name, entries) in &kf.groups {
        if name == DEFAULT_SECTION {
            continue;
        }
        let mut rule = defaults.clone();
        rule.name = name.clone();
        errors.extend(read_section(name, entries, &mut rule));
        rules.push(rule);
    }
    if rules.is_empty() {
        errors.push("No configuration rules found. Nothing to do.".into());
    }
    (Rules(rules), errors)
}

/// Load the configuration; on any error, log the messages and return Err.
pub fn load(path: &Path) -> Result<Rules, Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        vec![format!(
            "Cannot read configuration file '{}': {e}\nCopy over the example from \
             /usr/share/doc/waysuspend/examples/waysuspend.conf and adapt it.",
            path.display()
        )]
    })?;
    let (rules, errors) = parse_str(&text);
    for r in &rules.0 {
        log::debug!(
            "[{}] app_id={:?} wm_class={:?} wm_class_group={:?} wm_name={:?} delay={} \
             resume_every={} resume_for={} only_on_battery={} auto_on_battery={} \
             send_signals={} subtree={:?} downclock={} exec_suspend={:?} exec_resume={:?} \
             game_mode={} game_power_profile={:?}",
            r.name,
            r.needle_app_id,
            r.needle_wm_class,
            r.needle_wm_class_group,
            r.needle_wm_name,
            r.delay,
            r.resume_every,
            r.resume_for,
            r.only_on_battery,
            r.auto_on_battery,
            r.send_signals,
            r.subtree_pattern,
            r.downclock_on_battery,
            r.exec_suspend,
            r.exec_resume,
            r.game_mode,
            r.game_power_profile
        );
    }
    if errors.is_empty() {
        Ok(rules)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(title: &str, cls: &str, group: &str, app: &str) -> Window {
        Window {
            title: Some(title.into()),
            wm_class: Some(cls.into()),
            wm_class_group: Some(group.into()),
            app_id: Some(app.into()),
            ..Window::new(1)
        }
    }

    #[test]
    fn matching() {
        let (rules, errs) = parse_str(
            "[Default]\nonly_on_battery = false\n\
             [Firefox]\nmatch_app_id_contains = Firefox\n\
             [Chromium]\nmatch_wm_class_contains = chromium\n\
             [Titled]\nmatch_wm_name_contains = - Oracle VM\nmatch_wm_class_contains = VirtualBox\n",
        );
        assert!(errs.is_empty(), "{errs:?}");
        let name = |w: &Window| rules.for_window(w).map(|i| rules.0[i].name.clone());
        assert_eq!(
            name(&win("M", "firefox", "firefox", "firefox")).unwrap(),
            "Firefox"
        );
        assert_eq!(
            name(&win("M", "Navigator", "Firefox", "Firefox")).unwrap(),
            "Firefox"
        );
        let flatpak = win(
            "x",
            "org.mozilla.firefox",
            "org.mozilla.firefox",
            "org.mozilla.firefox",
        );
        assert_eq!(name(&flatpak).unwrap(), "Firefox");
        assert_eq!(name(&win("x", "chromium", "c", "c")).unwrap(), "Chromium");
        assert!(name(&win("x", "Chromium", "C", "C")).is_none()); // Legacy needles: case-sensitive
        let vb = win(
            "Win10 - Oracle VM VirtualBox",
            "VirtualBox Machine",
            "x",
            "x",
        );
        assert_eq!(name(&vb).unwrap(), "Titled");
        assert!(name(&win("VirtualBox Manager", "VirtualBox Manager", "x", "x")).is_none());
        assert!(name(&Window::new(5)).is_none());
        assert!(!rules.0[0].only_on_battery);
    }

    #[test]
    fn default_inheritance() {
        let (rules, errs) = parse_str(
            "[Default]\nsuspend_subtree_pattern = .\nsuspend_delay = 7\nexec_suspend = true\n\
             [A]\nmatch_app_id_contains = a\nsuspend_subtree_pattern = foo\n\
             [B]\nmatch_app_id_contains = b\nsuspend_subtree_pattern = bar\n\
             [C]\nmatch_app_id_contains = c\n",
        );
        assert!(errs.is_empty());
        let r = &rules.0;
        assert_eq!(r[0].subtree_pattern.as_deref(), Some("foo"));
        assert_eq!(r[1].subtree_pattern.as_deref(), Some("bar"));
        assert_eq!(r[2].subtree_pattern.as_deref(), Some("."));
        assert!(r[2].subtree_regex.is_some());
        assert_eq!(r[2].delay, 7);
        assert_eq!(r[2].exec_suspend.as_deref(), Some("true"));
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn errors() {
        for bad in [
            "[A]\nsuspend_delay = 1\n",
            "[A]\nmatch_app_id_contains = a\nbogus_key = 1\n",
            "[A]\nmatch_app_id_contains = a\nsuspend_subtree_pattern = (\n",
            "[A]\nmatch_app_id_contains = a\nsend_signals = maybe\n",
            "[A]\nmatch_app_id_contains = a\nsuspend_delay = soon\n",
            "",
            "key = outside\n",
        ] {
            assert!(!parse_str(bad).1.is_empty(), "accepted: {bad:?}");
        }
        assert!(load(Path::new("/nonexistent/waysuspend.conf")).is_err());
    }

    #[test]
    fn clamping_and_bools() {
        let (rules, errs) = parse_str(
            "[A]\nmatch_app_id_contains = a\nsuspend_delay = 0\nresume_every = 0\n\
             resume_for = 999999\ndownclock_on_battery = 42\nsend_signals = 0\nonly_on_battery = TRUE\n",
        );
        assert!(errs.is_empty(), "{errs:?}");
        let r = &rules.0[0];
        assert_eq!(
            (
                r.delay,
                r.resume_every,
                r.resume_for,
                r.downclock_on_battery
            ),
            (1, 0, 65535, 9)
        );
        assert!(!r.send_signals && r.only_on_battery);
    }

    #[test]
    fn game_keys() {
        let (rules, errs) = parse_str(
            "[Default]\ngame_power_profile = performance\n\
             [Steam]\nmatch_app_id_contains = steam_app_\ngame_mode = true\n\
             [Quiet]\nmatch_app_id_contains = quiet\ngame_mode = 1\ngame_power_profile =\n\
             [Browser]\nmatch_app_id_contains = firefox\n",
        );
        assert!(errs.is_empty(), "{errs:?}");
        let r = &rules.0;
        assert!(r[0].game_mode && r[1].game_mode && !r[2].game_mode);
        assert_eq!(r[0].game_power_profile.as_deref(), Some("performance"));
        assert_eq!(r[1].game_power_profile, None);
        assert_eq!(r[2].game_power_profile.as_deref(), Some("performance"));
        assert!(!Rule::default().game_mode);
        assert!(
            !parse_str("[A]\nmatch_app_id_contains = a\ngame_mode = yes\n")
                .1
                .is_empty()
        );
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../data/waysuspend.conf");
        let (rules, errs) = parse_str(text);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(rules.0.len() >= 5);
        // The upstream Firefox subtree pattern uses an escaped slash
        assert!(rules
            .0
            .iter()
            .any(|r| r.name == "Firefox" && r.subtree_regex.is_some()));
    }
}
