//! The documents agree with the program: the `console` examples print what the documents show,
//! `docs/CLI.md` describes the commands and options that there are, and links point to something.
//! And no file of the tests is forgotten.
//!
//! The Rust examples are documentation tests, see the end of `src/lib.rs`.
#![cfg(all(feature = "cli", feature = "datafusion"))]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

const PROGRAM: &str = env!("CARGO_BIN_EXE_protium");
const CLI_GUIDE: &str = "docs/CLI.md";

fn read(document: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(document);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// --- Examples ---------------------------------------------------------------

/// The inputs of the examples. `cat` of one of them creates it, with the lines that the document
/// shows. All other files must come from an earlier command.
const INPUTS: [&str; 10] = [
    "events.csv",
    "signal.csv",
    "cells.json",
    "day1.csv",
    "day2.csv",
    "day3.csv",
    "prices.csv",
    "prices.schema.json",
    "users.csv",
    "calls.asn",
];

/// Four records of the module `Calls` in the part "Records in BER and DER".
const CALLS: &str = "\
    a021800864000021436587f981079194712143658782092405011234562b020083013d\
    a133800864000021436587f982092405011235002b0200a40680040a000001\
    a5143009800204b08103015f903007800105810202bc\
    a018800864000089674523f182092405012359592d0530830105\
    a127800864000089674523f182092405020000012d0530a40e810c686f73742e6578616d706c65a500";

struct Example {
    line: usize,
    command: String,
    shown: Vec<String>,
}

/// The commands in the `console` blocks of a document. `$ ` starts a command and `> ` continues
/// it. The lines after it are what it prints.
fn examples(document: &str) -> Vec<Example> {
    let mut found: Vec<Example> = Vec::new();
    let (mut inside, mut blocks) = (false, 0);
    for (index, line) in document.lines().enumerate() {
        if line.starts_with("```") {
            inside = line == "```console";
            blocks += usize::from(inside);
        } else if inside && let Some(command) = line.strip_prefix("$ ") {
            let command = command.to_owned();
            found.push(Example {
                line: index + 1,
                command,
                shown: Vec::new(),
            });
        } else if inside {
            let example = found.last_mut().expect("a command comes before its output");
            match line.strip_prefix("> ") {
                Some(more) => example.command += &format!("\n{more}"),
                None => example.shown.push(line.to_owned()),
            }
        }
    }
    let written = document.matches("```console").count();
    assert!(
        blocks > 0 && blocks == written,
        "only {blocks} of {written} blocks are found"
    );
    found
}

/// The words of a line without what may differ: sizes in bytes and percent, the width of a table,
/// and the version of the program.
fn comparable(line: &str) -> Vec<&str> {
    if line.starts_with("Writer:") {
        return Vec::new();
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    let is_size = |i: usize| words[i].ends_with('%') || words.get(i + 1) == Some(&"bytes");
    let is_border = |i: usize| words[i].starts_with("|--");
    let kept = (0..words.len()).filter(|&i| !is_size(i) && !is_border(i));
    kept.map(|i| words[i]).collect()
}

/// Runs the examples of a document in an empty folder, one after the other. Those that show an
/// error must fail, and all others succeed.
fn run_examples(document: &str) {
    let folder = tempfile::tempdir().unwrap();
    let calls: Vec<u8> = (0..CALLS.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&CALLS[i..i + 2], 16).unwrap())
        .collect();
    std::fs::write(folder.path().join("calls.ber"), calls).unwrap();
    let programs = Path::new(PROGRAM).parent().unwrap().display();
    let path = format!("{programs}:{}", std::env::var("PATH").unwrap());

    let mut problems = Vec::new();
    for Example {
        line,
        command,
        shown,
    } in examples(&read(document))
    {
        if let Some(name) = command.strip_prefix("cat ")
            && INPUTS.contains(&name)
        {
            std::fs::write(folder.path().join(name), shown.join("\n") + "\n").unwrap();
        }
        let output = Command::new("bash")
            .args(["-c", &format!("exec 2>&1\n{command}")])
            .current_dir(folder.path())
            .env("PATH", &path)
            .output()
            .unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        let same = printed
            .lines()
            .map(comparable)
            .eq(shown.iter().map(|line| comparable(line)));
        let fails = shown.iter().any(|line| line.starts_with("error:"));
        if !same || output.status.success() == fails {
            let status = output.status;
            problems.push(format!(
                "{document}:{line}: `{command}` ends with {status} and prints\n{printed}"
            ));
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn the_examples_of_the_readme_print_what_it_shows() {
    run_examples("README.md");
}

#[test]
fn the_examples_of_the_command_line_guide_print_what_it_shows() {
    run_examples(CLI_GUIDE);
}

// --- Commands and options ---------------------------------------------------

/// All words such as `--delimiter`.
fn options(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        .filter(|word| word.len() > 2 && word.starts_with("--") && !word[2..].starts_with('-'))
        .collect()
}

/// The help of a command and of all its subcommands, each with the name.
fn find_commands(name: &str, found: &mut Vec<(String, String)>) {
    let output = Command::new(PROGRAM)
        .args(name.split_whitespace())
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    let (_, commands) = help.split_once("\nCommands:\n").unwrap_or_default();
    for line in commands.lines().take_while(|line| !line.is_empty()) {
        match line.split_whitespace().next() {
            Some("help") | None => {}
            Some(next) => find_commands(format!("{name} {next}").trim(), found),
        }
    }
    found.push((name.to_owned(), help));
}

/// The parts of the guide about a command: its chapter, and all sections that mention it.
fn parts_about<'a>(name: &str, guide: &'a str) -> Vec<&'a str> {
    let (title, typed) = (format!("{name}\n"), format!("protium {name}"));
    let named = format!("`{name}`");
    let mut parts = Vec::new();
    for chapter in guide.split("\n## ") {
        let own = chapter.starts_with(&title);
        let about = |part: &&str| own || part.contains(&typed) || part.contains(&named);
        parts.extend(chapter.split("\n### ").filter(about));
    }
    parts
}

#[test]
fn the_command_line_guide_describes_the_commands_and_options_that_there_are() {
    // Every command has the first two, and cargo the others.
    const ALWAYS: [&str; 5] = ["--help", "--version", "--features", "--locked", "--path"];
    let guide = read(CLI_GUIDE);
    let mut commands = Vec::new();
    find_commands("", &mut commands);

    let mut missing = Vec::new();
    let mut known = BTreeSet::from(ALWAYS);
    for (name, help) in &commands {
        let parts = parts_about(name, &guide);
        if parts.is_empty() {
            missing.push(name.clone());
        }
        let described: BTreeSet<&str> = parts.iter().copied().flat_map(options).collect();
        let lines = help.lines().map(str::trim_start);
        for line in lines.filter(|line| line.starts_with('-')) {
            // `-o` is enough for `-o, --output <OUTPUT>`.
            let short = line.split_once(", ").map(|(short, _)| format!(" {short} "));
            let used = short.is_some_and(|short| parts.iter().any(|part| part.contains(&short)));
            for option in options(line) {
                if !used && !described.contains(option) && !ALWAYS.contains(&option) {
                    missing.push(format!("{name} {option}"));
                }
                known.insert(option);
            }
        }
    }
    assert!(missing.is_empty(), "not in {CLI_GUIDE}: {missing:#?}");
    let unknown: Vec<_> = options(&guide).difference(&known).copied().collect();
    assert!(
        unknown.is_empty(),
        "only in {CLI_GUIDE}, no command has it: {unknown:?}"
    );
}

// --- Links ------------------------------------------------------------------

/// The part of a link that GitHub makes from a heading.
fn anchor(heading: &str) -> String {
    let text = heading.trim().to_lowercase().replace(' ', "-");
    text.chars()
        .filter(|c| c.is_alphanumeric() || "-_".contains(*c))
        .collect()
}

/// The lines of a document that are not in a code block.
fn prose(document: &str) -> impl Iterator<Item = &str> {
    let mut code = false;
    document.lines().filter(move |line| {
        let fence = line.trim_start().starts_with("```");
        code ^= fence;
        !code && !fence
    })
}

#[test]
fn links_between_the_documents_point_to_a_file_and_a_heading() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // The published package does not have all the files that the documents link to.
    if !root.join(".github").exists() {
        return;
    }
    let mut documents = Vec::new();
    for folder in [
        "", "docs", "docs/pco", "data", "duckdb", "python", "scripts",
    ] {
        for entry in std::fs::read_dir(root.join(folder)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "md") {
                documents.push(path);
            }
        }
    }
    let mut broken = Vec::new();
    for path in documents {
        let document = std::fs::read_to_string(&path).unwrap();
        for link in prose(&document).flat_map(|line| line.split("](").skip(1)) {
            // A title can follow the address.
            let link = link.split([')', ' ']).next().unwrap();
            if link.contains("://") || link.starts_with("mailto:") {
                continue;
            }
            let (file, part) = link.split_once('#').unwrap_or((link, ""));
            let target = if file.is_empty() {
                path.clone()
            } else {
                path.with_file_name(file)
            };
            let found = target.exists()
                && (part.is_empty()
                    || std::fs::read_to_string(&target).is_ok_and(|text| {
                        prose(&text)
                            .filter(|line| line.starts_with('#'))
                            .any(|line| anchor(line.trim_start_matches('#')) == part)
                    }));
            if !found {
                let from = path.strip_prefix(root).unwrap().display();
                broken.push(format!("{from}: {link}"));
            }
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

// --- Tests ------------------------------------------------------------------

/// The tests in a file that `main.rs` does not name would never run.
#[test]
fn every_file_of_the_tests_belongs_to_a_program() {
    let mut forgotten = Vec::new();
    for folder in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")).unwrap() {
        let folder = folder.unwrap().path();
        let Ok(program) = std::fs::read_to_string(folder.join("main.rs")) else {
            continue;
        };
        for file in std::fs::read_dir(&folder).unwrap() {
            let file = file.unwrap().path();
            let name = file.file_stem().unwrap().to_str().unwrap();
            if name != "main" && !program.contains(&format!("\nmod {name};\n")) {
                forgotten.push(file);
            }
        }
    }
    assert!(forgotten.is_empty(), "{forgotten:#?}");
}
