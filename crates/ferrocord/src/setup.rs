//! The interactive part of `ferrocord install`: pick which Discord apps go
//! through Ferrocord and which plugins run, then save the answers to
//! `config.toml`. Without a terminal (e.g. run by an installer) it asks nothing
//! and keeps the saved choices, defaulting to every installed app.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Result, bail};
use inquire::list_option::ListOption;
use inquire::validator::Validation;
use inquire::{Confirm, InquireError, MultiSelect, Text};

use crate::config::{self, Choices};
use crate::plugins::CATALOG;

const BANNER: &str = r"
 _____                                     _
|  ___|__ _ __ _ __ ___   ___ ___  _ __ __| |
| |_ / _ \ '__| '__/ _ \ / __/ _ \| '__/ _` |
|  _|  __/ |  | | | (_) | (_| (_) | | | (_| |
|_|  \___|_|  |_|  \___/ \___\___/|_|  \__,_|
";

/// Ask, save, and return the chosen channels; `None` if the user cancelled
/// (nothing is changed then).
pub fn run(cfg_path: &Path, installed: &[&'static str]) -> Result<Option<Vec<String>>> {
    if installed.is_empty() {
        bail!(if cfg!(target_os = "linux") {
            "no Discord Phoenix found. Install Discord's .deb or .tar.gz package (Flatpak and Snap \
             aren't supported), switch to Phoenix in its settings, then rerun this"
        } else if cfg!(target_os = "macos") {
            "no Discord Phoenix found. Switch to Phoenix in Discord's settings, then rerun this. If macOS \
             asked to let your terminal access other apps' data, it has to be allowed"
        } else {
            "no Phoenix Discord install found under %LOCALAPPDATA%; \
             use `ferrocord launch -- <cmd>` instead"
        });
    }
    let current = config::load(cfg_path);
    let saved: Vec<String> = current
        .channels()
        .map(|c| {
            c.iter()
                .filter(|c| installed.contains(&c.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_else(|| installed.iter().map(|c| (*c).to_owned()).collect());

    if !std::io::stdin().is_terminal() {
        return Ok(Some(saved));
    }

    println!("{BANNER}");
    println!("Ferrocord setup. Space to toggle, Enter to confirm, Esc to cancel.\n");

    // 1. Which Discord apps.
    let labels: Vec<&str> = installed.iter().map(|c| app_label(c)).collect();
    let preselected: Vec<usize> = (0..installed.len())
        .filter(|&i| saved.iter().any(|c| c == installed[i]))
        .collect();
    let Some(picked) = ask(MultiSelect::new(
        "Which Discord apps should run through Ferrocord?",
        labels,
    )
    .with_default(&preselected)
    .with_validator(|s: &[ListOption<&&str>]| {
        Ok(if s.is_empty() {
            Validation::Invalid("Pick at least one app".into())
        } else {
            Validation::Valid
        })
    })
    .raw_prompt())?
    else {
        return Ok(None);
    };
    let channels: Vec<String> = picked
        .iter()
        .map(|o| installed[o.index].to_owned())
        .collect();

    // 2. Which plugins.
    let labels: Vec<String> = CATALOG
        .iter()
        .map(|(name, what)| format!("{name}: {what}"))
        .collect();
    let preselected: Vec<usize> = (0..CATALOG.len())
        .filter(|&i| current.chosen(CATALOG[i].0))
        .collect();
    let Some(picked) = ask(MultiSelect::new("Which plugins do you want?", labels)
        .with_default(&preselected)
        .with_page_size(CATALOG.len())
        // inquire's built-in keys; spelled out so check/uncheck all is easy to find.
        .with_help_message("Space: check one   →: check all   ←: uncheck all   Enter: confirm")
        .raw_prompt())?
    else {
        return Ok(None);
    };
    let plugins: Vec<(&str, bool)> = CATALOG
        .iter()
        .enumerate()
        .map(|(i, (name, _))| (*name, picked.iter().any(|o| o.index == i)))
        .collect();
    let on = |name: &str| plugins.iter().any(|&(n, enabled)| n == name && enabled);

    // 3. Keywords, if KeywordLogger is on.
    let keywords = if on("KeywordLogger") {
        let existing = current.keywords().join(", ");
        let Some(answer) = ask(Text::new("Keywords to watch for (comma-separated):")
            .with_initial_value(&existing)
            .with_help_message("Matched case-insensitively; leave blank for none")
            .prompt())?
        else {
            return Ok(None);
        };
        Some(parse_keywords(&answer))
    } else {
        None
    };

    // 4. Confirm.
    println!();
    println!("  Apps:    {}", join_labels(&channels));
    let enabled: Vec<&str> = plugins.iter().filter(|p| p.1).map(|p| p.0).collect();
    println!(
        "  Plugins: {}",
        if enabled.is_empty() {
            "none".into()
        } else {
            enabled.join(", ")
        }
    );
    if let Some(words) = &keywords {
        println!(
            "  Keywords: {}",
            if words.is_empty() {
                "none".into()
            } else {
                words.join(", ")
            }
        );
    }
    println!();
    if cfg!(windows) {
        println!(
            "Windows will ask you to trust the Ferrocord certificate; choose Yes so it can read Discord's traffic."
        );
    }
    if cfg!(target_os = "macos") {
        println!(
            "macOS will ask for your password to trust the Ferrocord certificate, so it can read Discord's traffic."
        );
    }
    let Some(true) = ask(Confirm::new("Install with these settings?")
        .with_default(true)
        .prompt())?
    else {
        return Ok(None);
    };

    config::save(
        cfg_path,
        &Choices {
            channels: &channels,
            plugins: &plugins,
            keywords: keywords.as_deref(),
        },
    )?;
    Ok(Some(channels))
}

/// A prompt's answer, or `None` when the user pressed Esc or Ctrl+C.
fn ask<T>(answer: Result<T, InquireError>) -> Result<Option<T>> {
    match answer {
        Ok(v) => Ok(Some(v)),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn app_label(channel: &str) -> &'static str {
    match channel {
        "stable" => "Discord (Stable)",
        "canary" => "Discord Canary",
        "ptb" => "Discord PTB",
        _ => "Discord (unknown channel)",
    }
}

fn join_labels(channels: &[String]) -> String {
    channels
        .iter()
        .map(|c| app_label(c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `"rust, Ferrocord ,,"` → `["rust", "Ferrocord"]`.
fn parse_keywords(answer: &str) -> Vec<String> {
    answer
        .split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_trimmed_and_blanks_dropped() {
        assert_eq!(
            parse_keywords(" rust, Ferrocord ,, "),
            ["rust", "Ferrocord"]
        );
        assert!(parse_keywords("  ").is_empty());
    }

    #[test]
    fn catalog_has_a_label_for_every_channel() {
        for (channel, _, _) in crate::launch::CLIENTS {
            assert_ne!(app_label(channel), "Discord (unknown channel)");
        }
    }
}
