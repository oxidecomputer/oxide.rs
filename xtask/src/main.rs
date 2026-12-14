// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// Copyright 2023 Oxide Computer Company

#![forbid(unsafe_code)]

use std::{
    fs::File,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    time::Instant,
};

use clap::Parser;
use newline_converter::dos2unix;
use progenitor::codespace::Codespace;
use progenitor::typespace::TypespaceTrait;
use progenitor::{GenerationSettings, Generator, TagStyle};
use similar::{Algorithm, ChangeTag, TextDiff};

#[derive(Parser)]
#[command(name = "xtask")]
#[command(about = "build tasks")]
enum Xtask {
    #[command(about = "generate CLI and SDK code from oxide.json")]
    Generate {
        #[clap(long)]
        check: bool,
        #[clap(short = 'v', long)]
        verbose: bool,

        #[clap(long)]
        sdk: bool,
        #[clap(long)]
        cli: bool,
        #[clap(long)]
        httpmock: bool,
    },
}

fn main() -> Result<(), String> {
    let xtask = Xtask::parse();

    match xtask {
        Xtask::Generate {
            check,
            verbose,
            sdk,
            cli,
            httpmock,
        } => generate(check, verbose, sdk, cli, httpmock),
    }
}

// TODO flag to --check the generated file that we can use in CI to keep people
// from modifying the generated file by hand or forgetting to update it.
fn generate(
    check: bool,
    verbose: bool,
    mut sdk: bool,
    mut cli: bool,
    mut httpmock: bool,
) -> Result<(), String> {
    if !(sdk || cli || httpmock) {
        (sdk, cli, httpmock) = (true, true, true);
    }

    let start = Instant::now();
    let xtask_path = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let root_path = xtask_path.parent().unwrap().to_path_buf();
    let mut spec_path = root_path.clone();
    spec_path.push("oxide.json");

    let file = File::open(spec_path).unwrap();
    let spec = serde_json::from_reader(file).unwrap();
    let generator = Generator::build(
        GenerationSettings::default()
            .with_interface(progenitor::InterfaceStyle::Builder)
            .with_tag(TagStyle::Separate)
            .map_typespace_settings(|s| s.with_required_trait(TypespaceTrait::JsonSchema08)),
        &spec,
    )
    .unwrap();

    let mut error = false;
    let mut loc = 0;

    // TODO I'd like to generate a hash as well to have a way to check if the
    // spec has changed since the last generation.

    // SDK
    if sdk {
        println!("generating sdk:");

        let mod_space = generator.generate_sdk();

        // We make an outer "lib" wrapper Codespace and insert the generated
        // SDK as a mod since it drops into an existing hand-written lib.rs.
        let mut lib_space = Codespace::default();
        lib_space
            .add_mod_from_codespace("generated", mod_space)
            .unwrap();

        let sdk_src = root_path.join("sdk").join("src");

        for (path, code) in lib_space.into_files() {
            // Don't overwrite the hand-written lib.rs!
            if &path == "lib.rs" {
                continue;
            }

            print!("  {} ... ", path.display());
            std::io::stdout().flush().unwrap();

            let out_path = sdk_src.join(path);

            let contents = format_code(code.to_string());
            loc += contents.matches('\n').count();
            error |= output_contents(check, out_path, contents, verbose).is_err();
        }
    }

    // SDK httpmock library
    if httpmock {
        print!("generating httpmock ... ");
        std::io::stdout().flush().unwrap();
        let code = generator
            .generate_httpmock("oxide")
            .into_stream()
            .to_string();
        let contents = format_code(code);
        loc += contents.matches('\n').count();

        let mut out_path = root_path.clone();
        out_path.push("sdk-httpmock");
        out_path.push("src");
        out_path.push("generated_httpmock.rs");

        error |= output_contents(check, out_path, contents, verbose).is_err();
    }

    // CLI
    if cli {
        print!("generating cli ... ");
        std::io::stdout().flush().unwrap();
        let code = generator.generate_cli("oxide").into_stream().to_string();
        let contents = format_code(code);
        loc += contents.matches('\n').count();

        let mut out_path = root_path;
        out_path.push("cli");
        out_path.push("src");
        out_path.push("generated_cli.rs");

        error |= output_contents(check, out_path, contents, verbose).is_err();
    }

    let duration = Instant::now().duration_since(start).as_micros();
    println!(
        "generation took {:.3}s ({}us per line)",
        duration as f64 / 1_000_000_f64,
        duration / loc as u128,
    );

    if error {
        Err("Generated code is out of date relative to oxide.json".to_string())
    } else {
        Ok(())
    }
}

fn format_code(code: String) -> String {
    let contents = format!(
        "// The contents of this file are generated; do not modify them.\n\n{}",
        code,
    );
    // Format with the rustfmt of the toolchain running this xtask, so the
    // formatting changes only when rust-toolchain.toml does. Cargo sets
    // CARGO to its own binary at runtime; rustfmt lives beside it. Fall
    // back to the PATH when that is not the case. The options below are
    // unstable, but rustfmt applies options given on the command line
    // regardless of channel (see rust-lang/rustfmt#4081 and the discussion
    // on rust-lang/rustfmt#5379); only a config file is gated.
    let rustfmt = std::env::var_os("CARGO")
        .map(|cargo| {
            PathBuf::from(cargo).with_file_name(format!("rustfmt{}", std::env::consts::EXE_SUFFIX))
        })
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("rustfmt"));
    let mut rustfmt = Command::new(&rustfmt)
        .args([
            "--edition=2021",
            "--config=format_strings=true,normalize_doc_attributes=true,wrap_comments=true",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| {
            panic!(
                "failed to run {}: {e}\n\
                \"generate\" needs the rustfmt component of the current \
                toolchain: rustup component add rustfmt",
                rustfmt.display()
            )
        });
    let mut stdin = rustfmt.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(contents.as_bytes()));
    let output = rustfmt
        .wait_with_output()
        .expect("failed to wait for rustfmt");
    let written = writer.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    // rustfmt reports an option it did not apply as a warning and exits 0;
    // treat that as a failure, since the output would not match.
    if !output.status.success() || stderr.contains("Warning") {
        panic!("rustfmt failed ({}):\n{}", output.status, stderr);
    }
    written.expect("failed to write to rustfmt");
    let contents = String::from_utf8(output.stdout).expect("rustfmt output is utf8");

    // rustfmt has a bug where it can sometimes leave trailing whitespace on
    // wrapped comments. Fix it up. (See rust-lang/rustfmt#7069)
    let contents = regex::Regex::new(r"(?m) +$")
        .unwrap()
        .replace_all(&contents, "")
        .to_string();

    let contents = dos2unix(&contents);

    // Add newlines after end-braces at <= two levels of indentation. Rustfmt's
    // `blank_lines_lower_bound` is broken.
    let regex = regex::Regex::new(r"(\n\s*})(\n\s{0,8}[^} ])").unwrap();
    let contents = regex.replace_all(&contents, "$1\n$2");

    let regex = regex::Regex::new(r"(\n\s*///)(\S)").unwrap();
    regex.replace_all(&contents, "$1 $2").to_string()
}

fn output_contents(
    check: bool,
    out_path: PathBuf,
    contents: String,
    verbose: bool,
) -> Result<(), ()> {
    if check {
        let checked_in = std::fs::read_to_string(out_path).unwrap_or_default();
        let checked_in = dos2unix(&checked_in);
        if checked_in != contents {
            println!("❌");
            if verbose {
                show_diff(&checked_in, &contents);
            }
            return Err(());
        } else {
            println!("👍");
        }
    } else {
        std::fs::create_dir_all(out_path.parent().unwrap()).unwrap();
        std::fs::write(out_path, &contents).unwrap();
        println!("done.");
    }

    Ok(())
}

fn show_diff(expected: &str, actual: &str) {
    for hunk in TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .diff_lines(expected, actual)
        .unified_diff()
        .context_radius(5)
        .iter_hunks()
    {
        println!("{}", hunk.header());
        for change in hunk.iter_changes() {
            let marker = match change.tag() {
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
                ChangeTag::Equal => ' ',
            };
            print!("{}{}", marker, change);
            if change.missing_newline() {
                println!();
            }
        }
    }
}
