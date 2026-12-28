//! Shell completion candidates for the `bloat` CLI, driven by `cli/bloat.scrippo`
//! the same way `scrippo` completes from `cli/scrippo.scrippo`.
use crate::{authored, store};
use scriptopotamus::shell;
use std::collections::HashSet;
use std::path::Path;

/// The bloat CLI itself, as declared in `cli/bloat.scrippo`.
pub const CLI_SOURCE: &str = include_str!("../cli/bloat.scrippo");

pub fn emit(words: &[String]) {
    for candidate in candidates(words) {
        println!("{candidate}");
    }
}

pub fn candidates(words: &[String]) -> Vec<String> {
    if words.last().is_some_and(|w| w == "--tag" || w == "--as") {
        return Vec::new();
    }

    let mut out =
        shell::completion_candidates_from_source(Path::new("bloat.scrippo"), CLI_SOURCE, words);

    if words.is_empty() {
        out.extend(["-h", "--help", "-V", "--version"].into_iter().map(String::from));
    } else {
        let sub = words[0].as_str();
        let rest = &words[1..];
        let global = rest.iter().any(|w| w == "-g" || w == "--global");
        let positionals = positional_words(rest);
        let used: HashSet<&str> = positionals.iter().map(String::as_str).collect();

        match sub {
            "update" => {
                let global = store::effective_global(global);
                if !used.contains("scrippo") {
                    out.push("scrippo".to_string());
                }
                for item in store::list(global).unwrap_or_default() {
                    if !used.contains(item.name.as_str()) {
                        out.push(item.name);
                    }
                }
            }
            "uninstall" => {
                let global = store::effective_global(global);
                for item in store::list(global).unwrap_or_default() {
                    if !used.contains(item.name.as_str()) {
                        out.push(item.name);
                    }
                }
            }
            "info" if positionals.is_empty() => {
                for item in store::list(global).unwrap_or_default() {
                    out.push(item.name);
                }
            }
            "edit" | "delete" if positionals.is_empty() => {
                out.extend(authored::list_names(global));
            }
            "configure" => {
                let used_keys: HashSet<&str> = rest
                    .iter()
                    .filter_map(|w| w.split_once('=').map(|(k, _)| k))
                    .collect();
                for key in ["registry", "editor"] {
                    if !used_keys.contains(key) {
                        out.push(format!("{key}="));
                    }
                }
            }
            _ => {}
        }
    }

    out.sort();
    out.dedup();
    out
}

fn positional_words(words: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut after_double_dash = false;
    while i < words.len() {
        let word = &words[i];
        if !after_double_dash && word == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash && (word == "--tag" || word == "--as") {
            i += 2;
            continue;
        }
        if !after_double_dash && word.starts_with('-') {
            i += 1;
            continue;
        }
        out.push(word.clone());
        i += 1;
    }
    out
}
