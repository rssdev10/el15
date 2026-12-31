//! Looks on GitHub for a newer release of the application. It only reports the version:
//! downloading and installing stay with the user.

use std::time::Duration;

use anyhow::{Context, Result};
use semver::Version;
use serde::Deserialize;

/// `repository` in the workspace's `Cargo.toml`.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

pub fn current() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("cargo checks the version")
}

/// The page to download a new version from.
pub const RELEASES_PAGE: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases");

/// All recent releases rather than `releases/latest`: the library is released from the same
/// repository, and its release may be the latest one.
fn releases_api() -> Result<String> {
    let name = REPOSITORY
        .strip_prefix("https://github.com/")
        .context("the repository is not on GitHub")?
        .trim_end_matches('/')
        .trim_end_matches(".git");
    Ok(format!("https://api.github.com/repos/{name}/releases?per_page=30"))
}

/// The newest released version of the application. Blocks for up to `TIMEOUT`.
pub fn latest() -> Result<Version> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent("el15")
        .build()
        .into();
    let json = agent
        .get(releases_api()?)
        .header("Accept", "application/vnd.github+json")
        .call()?
        .body_mut()
        .read_to_string()?;
    newest(&json)
}

fn newest(json: &str) -> Result<Version> {
    serde_json::from_str::<Vec<Release>>(json)?
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        // `v0.1.5` is the application, `alientek-el15-v0.1.0` the library.
        .filter_map(|r| Version::parse(r.tag_name.strip_prefix('v')?).ok())
        .filter(|v| v.pre.is_empty())
        .max()
        .context("no release of the application found")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, prerelease: bool) -> String {
        format!(r#"{{"tag_name":"{tag}","draft":{draft},"prerelease":{prerelease},"assets":[]}}"#)
    }

    #[test]
    fn newest_is_the_highest_published_version_of_the_application() {
        let list = [
            release("alientek-el15-v9.0.0", false, false),
            release("v0.4.0", true, false),
            release("v0.3.0", false, true),
            release("v0.3.0-rc.1", false, false),
            release("v0.1.9", false, false),
            release("v0.1.10", false, false),
            release("nightly", false, false),
        ];
        assert_eq!(newest(&format!("[{}]", list.join(","))).unwrap(), Version::new(0, 1, 10));
    }

    #[test]
    fn an_answer_without_a_release_is_an_error() {
        assert!(newest("[]").is_err());
        assert!(newest(r#"{"message":"API rate limit exceeded"}"#).is_err());
    }

    /// Fails when `repository` in Cargo.toml becomes something the check cannot use.
    #[test]
    fn the_address_comes_from_the_repository_in_cargo_toml() {
        let api = releases_api().unwrap();
        let name = api.strip_prefix("https://api.github.com/repos/").unwrap();
        let name = name.strip_suffix("/releases?per_page=30").unwrap();
        assert_eq!(name.split('/').count(), 2, "{api}");
        assert_eq!(RELEASES_PAGE, format!("https://github.com/{name}/releases"));
    }

    /// `cargo test -p el15-app asks_github -- --ignored`
    #[test]
    #[ignore = "needs the network"]
    fn asks_github() {
        assert!(latest().unwrap() >= Version::new(0, 1, 4));
    }
}
