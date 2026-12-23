//! Embeds every catalog under `locales/<language>/*.ftl` into `OUT_DIR/locales.rs`.

use std::fs;
use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
    println!("cargo::rerun-if-changed={}", root.display());
    let mut languages: Vec<_> = fs::read_dir(&root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .collect();
    languages.sort_by_key(|entry| entry.file_name());
    let mut out = String::from("pub(crate) static LOCALES: &[(&str, &[(&str, &str)])] = &[\n");
    for language in languages {
        let directory = language.path();
        println!("cargo::rerun-if-changed={}", directory.display());
        let mut files: Vec<_> = fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "ftl"))
            .collect();
        files.sort();
        let name = language.file_name().to_string_lossy().into_owned();
        out.push_str(&format!("    ({name:?}, &[\n"));
        for file in files {
            println!("cargo::rerun-if-changed={}", file.display());
            let file_name = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push_str(&format!(
                "        ({file_name:?}, include_str!({:?})),\n",
                file.display().to_string()
            ));
        }
        out.push_str("    ]),\n");
    }
    out.push_str("];\n");
    let target = Path::new(&std::env::var("OUT_DIR").unwrap_or_default()).join("locales.rs");
    fs::write(target, out).expect("writing locales.rs");
}
