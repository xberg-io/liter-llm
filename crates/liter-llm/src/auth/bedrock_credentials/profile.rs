//! Minimal AWS shared-config parsing for the credential chain.
//!
//! Only the keys the chain consumes are read.  The parser follows the shared
//! config format closely enough for `[default]`, `[profile name]`,
//! `[sso-session name]`, quoted values and repeated keys (last one wins).

use std::collections::BTreeMap;
use std::path::PathBuf;

/// One INI section: lower-cased key to trimmed value.
pub(crate) type Section = BTreeMap<String, String>;

/// Parse an INI document into its sections, preserving section names as written.
pub(crate) fn parse_sections(text: &str) -> BTreeMap<String, Section> {
    let mut sections: BTreeMap<String, Section> = BTreeMap::new();
    let mut current: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            let name = name.trim().to_owned();
            sections.entry(name.clone()).or_default();
            current = Some(name);
            continue;
        }
        let Some(section) = current.as_ref() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|quoted| quoted.strip_suffix('"'))
            .unwrap_or(value);
        sections
            .entry(section.clone())
            .or_default()
            .insert(key, value.to_owned());
    }

    sections
}

/// Merge the selected profile's config and credentials sections.
///
/// `AWS_CONFIG_FILE` uses `[profile name]` for a non-default profile while the
/// credentials file uses `[name]`; both spellings are accepted in either file.
pub(crate) fn profile_values(
    config: &BTreeMap<String, Section>,
    credentials: &BTreeMap<String, Section>,
    name: &str,
) -> Section {
    let mut values = Section::new();
    let config_name = if name == "default" {
        "default".to_owned()
    } else {
        format!("profile {name}")
    };
    for section in [config.get(&config_name), config.get(name)].into_iter().flatten() {
        values.extend(section.clone());
    }
    if let Some(section) = credentials.get(name) {
        values.extend(section.clone());
    }
    values
}

/// `~/.aws/config`, or `AWS_CONFIG_FILE`.
pub(crate) fn config_path() -> Option<PathBuf> {
    std::env::var_os("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".aws").join("config")))
}

/// `~/.aws/credentials`, or `AWS_SHARED_CREDENTIALS_FILE`.
pub(crate) fn credentials_path() -> Option<PathBuf> {
    std::env::var_os("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".aws").join("credentials")))
}

/// `~/.aws/sso/cache`.
pub(crate) fn sso_cache_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".aws").join("sso").join("cache"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_comments_and_quotes() {
        let sections = parse_sections(
            "# comment\n[default]\naws_access_key_id = AKIA\nregion = \"eu-west-1\"\n[profile a.b]\ns3 =\n",
        );
        assert_eq!(sections["default"]["aws_access_key_id"], "AKIA");
        assert_eq!(sections["default"]["region"], "eu-west-1");
        assert_eq!(sections["profile a.b"]["s3"], "");
        assert_eq!(sections.len(), 2);
    }

    #[test]
    fn last_repeated_key_wins() {
        let sections = parse_sections("[default]\nregion = first\nregion = second\n");
        assert_eq!(sections["default"]["region"], "second");
    }

    #[test]
    fn merges_config_and_credentials_with_credentials_winning() {
        let config = parse_sections("[profile work]\nregion = us-west-2\naws_access_key_id = FROM_CONFIG\n");
        let credentials = parse_sections("[work]\naws_access_key_id = FROM_CREDENTIALS\n");
        let values = profile_values(&config, &credentials, "work");
        assert_eq!(values["region"], "us-west-2");
        assert_eq!(values["aws_access_key_id"], "FROM_CREDENTIALS");
    }

    #[test]
    fn default_profile_uses_bare_section_in_both_files() {
        let config = parse_sections("[default]\nregion = us-east-1\n");
        let credentials = parse_sections("[default]\naws_secret_access_key = secret\n");
        let values = profile_values(&config, &credentials, "default");
        assert_eq!(values["region"], "us-east-1");
        assert_eq!(values["aws_secret_access_key"], "secret");
    }
}
