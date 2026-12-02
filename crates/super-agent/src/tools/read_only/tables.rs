//! The lists of the read-only check, built from `lists.json`: the commands
//! where any argument is fine, the exact forms, and the commands whose
//! options are checked one by one. Nobody types an option list by hand; the
//! file is written from the tables the check follows.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

use serde::Deserialize;
use serde::de::{MapAccess, Visitor};

/// What an option on a list takes as its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) enum Kind {
    /// No value.
    #[serde(rename = "none")]
    None,
    /// Digits only.
    #[serde(rename = "number")]
    Number,
    /// Any text that does not start with a dash.
    #[serde(rename = "string")]
    Text,
    /// Exactly one character.
    #[serde(rename = "char")]
    Character,
    /// Exactly the text `{}`.
    #[serde(rename = "{}")]
    Braces,
    /// Exactly the text `EOF`.
    #[serde(rename = "EOF")]
    Eof,
}

/// A command whose options are checked.
#[derive(Debug)]
pub(crate) struct Entry {
    /// The first words of a command this entry is for, one to three.
    pub key: Vec<String>,
    /// The same words joined by a blank, as the file writes them.
    pub name: String,
    pub options: HashMap<String, Kind>,
    /// A `--` ends the options, and the words after it are not looked at.
    pub double_dash_ends_options: bool,
    /// The file says the command has a rule beyond its list.
    pub has_a_rule_of_its_own: bool,
}

/// Every list of the check.
#[derive(Debug)]
pub(crate) struct Tables {
    /// Commands of one word that pass with any arguments.
    pub any_arguments: HashSet<String>,
    /// Commands of more words that pass with any arguments their own rule
    /// lets through, such as `docker ps`.
    pub any_arguments_after: Vec<Vec<String>>,
    /// Whole commands that pass exactly as written.
    pub exact_forms: Vec<Vec<String>>,
    /// Commands that may carry a file pattern outside quotes.
    pub may_carry_a_pattern: HashSet<String>,
    /// Options that make `find` not read-only.
    pub find_refused_options: HashSet<String>,
    /// Redirect operators that are fine with any target.
    pub redirects_always_fine: HashSet<String>,
    /// The commands `xargs` may run.
    pub xargs_may_run: HashSet<String>,
    /// The commands with checked options, in the order the first fitting
    /// key is looked for.
    pub checked_options: Vec<Entry>,
}

impl Tables {
    /// The entry whose key is the first words of `words`. The first key in
    /// the table's order wins, so `git remote show` is found before
    /// `git remote`.
    pub(crate) fn entry_for(&self, words: &[String]) -> Option<&Entry> {
        self.checked_options
            .iter()
            .find(|entry| words.len() >= entry.key.len() && words[..entry.key.len()] == entry.key)
    }
}

#[derive(Deserialize)]
struct RawEntry {
    options: HashMap<String, Kind>,
    double_dash_ends_options: bool,
    has_a_rule_of_its_own: bool,
}

/// The entries of an object in the order the file has them.
struct InOrder(Vec<(String, RawEntry)>);

impl<'de> Deserialize<'de> for InOrder {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;

        impl<'de> Visitor<'de> for Entries {
            type Value = InOrder;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an object of commands with their options")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<InOrder, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, RawEntry>()? {
                    entries.push(entry);
                }
                Ok(InOrder(entries))
            }
        }

        deserializer.deserialize_map(Entries)
    }
}

#[derive(Deserialize)]
struct RawLists {
    any_arguments: Vec<String>,
    exact_forms: Vec<Vec<String>>,
    may_carry_an_unquoted_pattern: Vec<String>,
    find_refused_options: Vec<String>,
    redirect_operators_always_fine: Vec<String>,
    xargs_may_run: Vec<String>,
    checked_options: InOrder,
}

fn words(text: &str) -> Vec<String> {
    text.split(' ').map(str::to_string).collect()
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let raw: RawLists = serde_json::from_str(include_str!("lists.json"))
        .expect("lists.json holds the lists of the read-only check");
    let (one_word, more_words): (Vec<String>, Vec<String>) = raw
        .any_arguments
        .into_iter()
        .partition(|command| !command.contains(' '));
    Tables {
        any_arguments: one_word.into_iter().collect(),
        any_arguments_after: more_words.iter().map(|command| words(command)).collect(),
        exact_forms: raw.exact_forms,
        may_carry_a_pattern: raw.may_carry_an_unquoted_pattern.into_iter().collect(),
        find_refused_options: raw.find_refused_options.into_iter().collect(),
        redirects_always_fine: raw.redirect_operators_always_fine.into_iter().collect(),
        xargs_may_run: raw.xargs_may_run.into_iter().collect(),
        checked_options: raw
            .checked_options
            .0
            .into_iter()
            .map(|(name, entry)| Entry {
                key: words(&name),
                name,
                options: entry.options,
                double_dash_ends_options: entry.double_dash_ends_options,
                has_a_rule_of_its_own: entry.has_a_rule_of_its_own,
            })
            .collect(),
    }
});

/// The lists, read from the file once.
pub(crate) fn tables() -> &'static Tables {
    &TABLES
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn the_file_gives_every_list() {
        let tables = tables();
        assert_eq!(tables.any_arguments.len(), 45);
        assert_eq!(
            tables.any_arguments_after,
            vec![text(&["docker", "ps"]), text(&["docker", "images"])]
        );
        assert_eq!(tables.exact_forms.len(), 7);
        assert_eq!(tables.may_carry_a_pattern.len(), 31);
        assert_eq!(tables.find_refused_options.len(), 11);
        assert_eq!(tables.redirects_always_fine.len(), 4);
        assert_eq!(tables.xargs_may_run.len(), 8);
        assert_eq!(tables.checked_options.len(), 53);
        let options: usize = tables
            .checked_options
            .iter()
            .map(|entry| entry.options.len())
            .sum();
        assert_eq!(options, 1503);
    }

    #[test]
    fn the_entries_keep_the_order_of_the_file() {
        let names: Vec<&str> = tables()
            .checked_options
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names.first(), Some(&"xargs"));
        assert_eq!(names.last(), Some(&"test"));
        let show = names.iter().position(|name| *name == "git remote show");
        let remote = names.iter().position(|name| *name == "git remote");
        assert!(show < remote);
    }

    #[test]
    fn the_first_fitting_key_wins() {
        let tables = tables();
        let found = |words: &[&str]| {
            tables
                .entry_for(&text(words))
                .map(|entry| entry.name.as_str())
        };
        assert_eq!(
            found(&["git", "remote", "show", "origin"]),
            Some("git remote show")
        );
        assert_eq!(found(&["git", "remote", "-v"]), Some("git remote"));
        assert_eq!(
            found(&["git", "config", "--get", "user.name"]),
            Some("git config --get")
        );
        assert_eq!(found(&["git", "config", "user.name"]), None);
        assert_eq!(found(&["git", "-C", ".", "log"]), None);
        assert_eq!(found(&["sort"]), Some("sort"));
        assert_eq!(found(&["awk"]), None);
    }

    #[test]
    fn an_option_knows_what_it_takes() {
        let tables = tables();
        let xargs = tables
            .entry_for(&text(&["xargs"]))
            .expect("xargs has an entry");
        assert_eq!(xargs.options.get("-0"), Some(&Kind::None));
        assert_eq!(xargs.options.get("-n"), Some(&Kind::Number));
        assert_eq!(xargs.options.get("-I"), Some(&Kind::Braces));
        assert_eq!(xargs.options.get("-E"), Some(&Kind::Eof));
        assert_eq!(xargs.options.get("-d"), Some(&Kind::Character));
        let sort = tables
            .entry_for(&text(&["sort"]))
            .expect("sort has an entry");
        assert_eq!(sort.options.get("-k"), Some(&Kind::Text));
        assert_eq!(sort.options.get("-o"), None);
        assert!(sort.double_dash_ends_options);
        let ps = tables.entry_for(&text(&["ps"])).expect("ps has an entry");
        assert!(!ps.double_dash_ends_options);
    }
}
