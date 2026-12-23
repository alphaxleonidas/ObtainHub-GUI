use crate::cli::{AssetsArgs, OutputFormat};
use crate::core::registries::github_get_with_retry;
use crate::core::ConfigManager;
use anyhow::Result;
use serde_json::{json, Value};

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

pub async fn execute(args: AssetsArgs, config: &ConfigManager, format: OutputFormat) -> Result<()> {
    let valid = args
        .repo
        .split_once('/')
        .map(|(owner, name)| valid_segment(owner) && valid_segment(name))
        .unwrap_or(false);
    if !valid {
        anyhow::bail!("Repository must look like owner/repo (got '{}')", args.repo);
    }

    let token_owned = config.github_token();
    let token = token_owned.as_deref();
    let list_newest = args.prerelease && args.tag.is_none();
    let url = match &args.tag {
        Some(tag) => format!(
            "https://api.github.com/repos/{}/releases/tags/{}",
            args.repo,
            urlencoding::encode(tag)
        ),
        None if list_newest => format!("https://api.github.com/repos/{}/releases?per_page=1", args.repo),
        None => format!("https://api.github.com/repos/{}/releases/latest", args.repo),
    };

    let resp = github_get_with_retry(&url, token)?;
    match resp.status_code {
        200..=299 => {}
        403 | 429 => anyhow::bail!(
            "GitHub API rate limited or access denied ({}). Add a token to raise the limit.",
            resp.status_code
        ),
        404 => anyhow::bail!("No release found for {}", args.repo),
        code => anyhow::bail!("GitHub API error {}", code),
    }

    let body: Value = resp.json()?;
    let release = if list_newest {
        body.get(0).cloned().unwrap_or(Value::Null)
    } else {
        body
    };

    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if tag.is_empty() {
        anyhow::bail!("No release found for {}", args.repo);
    }
    let prerelease = release
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let assets: Vec<Value> = release
        .get("assets")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|a| {
                    json!({
                        "name": a.get("name").and_then(Value::as_str).unwrap_or(""),
                        "size": a.get("size").and_then(Value::as_u64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    match format {
        OutputFormat::Json => {
            let out = json!({ "tag": tag, "prerelease": prerelease, "assets": assets });
            println!("{}", serde_json::to_string(&out)?);
        }
        _ => {
            println!("Release {}{}", tag, if prerelease { " (pre-release)" } else { "" });
            for a in &assets {
                println!("  {}  ({} bytes)", a["name"].as_str().unwrap_or(""), a["size"]);
            }
        }
    }
    Ok(())
}
