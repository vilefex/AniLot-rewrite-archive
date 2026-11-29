//! Проверка обновлений через GitHub Releases. Сообщает о новой версии, но ничего не устанавливает.
//! Номер релиза совпадает с номером на GitHub: «AniLot v11» (тег `anilot-11`) → 11.

use crate::storage::store;
use crate::util::{http, now_secs, AniError, Result};
use serde_json::Value;

pub const RELEASE_NUMBER: u32 = 11;
pub const RELEASES_API_URL: &str = "https://api.github.com/repos/vilefex/AniLot/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/vilefex/AniLot/releases/latest";

pub fn release_name() -> String {
    format!("v{RELEASE_NUMBER}")
}

#[derive(Clone, Debug, Default)]
pub struct UpdateInfo {
    pub tag: String,
    pub name: String,
    pub notes: String,
    pub page_url: String,
    pub download_url: Option<String>,
    pub published_at: String,
    pub number: u32,
    pub is_newer: bool,
    pub is_older: bool,
}

impl UpdateInfo {
    pub fn display_name(&self) -> String {
        if self.number > 0 { format!("v{}", self.number) } else { self.name.clone() }
    }
}

/// Номер релиза из тега или названия: `anilot-11` → 11, `AniLot v10` → 10, `build-5` → 5.
pub fn parse_number(s: &str) -> u32 {
    let digits: String = s.chars().rev().take_while(|c| c.is_ascii_digit()).collect::<String>().chars().rev().collect();
    digits.parse().unwrap_or_else(|_| {
        s.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).last().and_then(|p| p.parse().ok()).unwrap_or(0)
    })
}

/// Расширения артефактов для текущей платформы.
pub fn asset_suffixes() -> &'static [&'static str] {
    if cfg!(target_os = "windows") {
        &[".exe"]
    } else if cfg!(target_os = "macos") {
        &[".dmg"]
    } else if cfg!(target_os = "android") {
        &[".apk"]
    } else if cfg!(target_os = "ios") {
        &[".ipa"]
    } else {
        &[".tar.zst", ".tar.gz"]
    }
}

pub fn parse_release(v: &Value, installed: u32) -> UpdateInfo {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let tag = s("tag_name");
    let name = s("name");
    let mut number = parse_number(&tag);
    if number == 0 {
        number = parse_number(&name);
    }
    let download_url = v.get("assets").and_then(|a| a.as_array()).and_then(|assets| {
        assets.iter().find_map(|a| {
            let n = a.get("name")?.as_str()?.to_lowercase();
            asset_suffixes().iter().any(|suf| n.ends_with(suf)).then(|| a.get("browser_download_url")?.as_str().map(|s| s.to_string())).flatten()
        })
    });
    UpdateInfo {
        tag,
        name,
        notes: s("body"),
        page_url: if s("html_url").is_empty() { RELEASES_PAGE_URL.into() } else { s("html_url") },
        download_url,
        published_at: s("published_at"),
        number,
        is_newer: number > installed,
        is_older: number > 0 && number < installed,
    }
}

pub async fn check() -> Result<UpdateInfo> {
    let resp = http().get(RELEASES_API_URL).header("Accept", "application/vnd.github+json").send().await?;
    if !resp.status().is_success() {
        return Err(AniError::Http(resp.status().as_u16()));
    }
    let v: Value = resp.json().await?;
    store().set("updates", "last_check", &now_secs());
    Ok(parse_release(&v, RELEASE_NUMBER))
}

pub fn last_check_secs() -> Option<u64> {
    store().get::<u64>("updates", "last_check")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers() {
        assert_eq!(parse_number("anilot-11"), 11);
        assert_eq!(parse_number("AniLot v10"), 10);
        assert_eq!(parse_number("build-5"), 5);
        assert_eq!(parse_number("nothing"), 0);
    }

    #[test]
    fn newer_and_older() {
        let v = json!({"tag_name": "anilot-12", "name": "AniLot v12", "html_url": "https://x", "assets": []});
        let u = parse_release(&v, 11);
        assert!(u.is_newer && !u.is_older);
        assert_eq!(u.display_name(), "v12");
        let u = parse_release(&json!({"tag_name": "anilot-9"}), 11);
        assert!(u.is_older && !u.is_newer);
    }
}
