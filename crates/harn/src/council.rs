//! The council: what other models think, asked through a script the project
//! names (`[flow] council`). harn runs it itself, outside the agent's sandbox,
//! so it cannot be skipped or stopped by a permission prompt.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde_json::Value;

/// One seat's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Opinion {
    pub seat: String,
    pub model: String,
    pub text: String,
}

/// Asks every seat of `command` about `material`. An error when none answers.
pub fn ask(command: &[String], root: &Path, prompt: &str, material: &str) -> Result<Vec<Opinion>> {
    let (program, args) = command
        .split_first()
        .context("the council has no command")?;
    // `new_id` is only unique within one process.
    let name = format!(
        "harn-council-{}-{}.md",
        std::process::id(),
        crate::board::new_id()
    );
    let file = std::env::temp_dir().join(name);
    // Exclusive and owner-only: the material holds the task and the diff.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&file)?, material.as_bytes())?;
    // The script has its own per-seat timeouts.
    let out = Command::new(program)
        .args(args)
        .arg(format!("--file={}", file.display()))
        .arg("--")
        .arg(prompt)
        .current_dir(root)
        .output();
    let _ = std::fs::remove_file(&file);
    let out = out.with_context(|| format!("could not run {program}"))?;
    let opinions = parse(&String::from_utf8_lossy(&out.stdout));
    if opinions.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("no seat answered. {}", err.trim());
    }
    Ok(opinions)
}

/// The end of `text`, for an error on a card. Redact first: a secret cut in
/// half no longer matches.
pub fn tail(text: &str) -> String {
    let end: Vec<char> = text.chars().rev().take(500).collect();
    end.into_iter().rev().collect()
}

/// The successful seats of the script's JSON (`round1.<seat>`).
fn parse(stdout: &str) -> Vec<Opinion> {
    let v: Value = serde_json::from_str(stdout).unwrap_or_default();
    let Some(seats) = v["round1"].as_object() else {
        return Vec::new();
    };
    seats
        .iter()
        .filter(|(_, r)| r["status"] == "success")
        .map(|(seat, r)| Opinion {
            seat: seat.clone(),
            model: r["model"].as_str().unwrap_or_default().into(),
            text: r["response"].as_str().unwrap_or_default().trim().into(),
        })
        .collect()
}

/// The opinions as markdown, one section per seat.
pub fn render(opinions: &[Opinion]) -> String {
    opinions
        .iter()
        .map(|o| format!("### {} ({})\n{}", o.seat, o.model, o.text))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_seats_that_answered() {
        let out = r#"{"round1":{"a":{"status":"success","model":"m","response":" ok "},
            "b":{"status":"error","error":"x"}}}"#;
        let got = parse(out);
        assert_eq!(got.len(), 1);
        assert_eq!(render(&got), "### a (m)\nok");
        assert!(parse("not json").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_material_is_readable_only_by_its_owner() {
        let script = r#"ls -l "${0#--file=}" | cut -c1-10 >mode
            echo '{"round1":{"a":{"status":"success","response":"ok"}}}'"#;
        let command = ["sh", "-c", script].map(String::from);
        let d = tempfile::tempdir().unwrap();
        ask(&command, d.path(), "p", "material").unwrap();
        let mode = std::fs::read_to_string(d.path().join("mode")).unwrap();
        assert_eq!(mode.trim(), "-rw-------");
    }
}
