//! Every TOML example in `docs/ocr.md` loads through the config contract
//! (`Config::load_text`, the validation `--check-config` runs), and each
//! model id names the provider table it sits under (`<provider>/<model>`),
//! so an example never puts a model under the wrong `[[providers]]`.

use lumen_server::config::Config;

const DOC: &str = include_str!("../../../docs/ocr.md");

/// The bodies of the ```toml blocks of `doc`, in order.
fn toml_blocks(doc: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<Vec<&str>> = None;
    for line in doc.lines() {
        match &mut current {
            None if line.trim_start().starts_with("```toml") => current = Some(Vec::new()),
            Some(lines) if line.trim_start().starts_with("```") => {
                blocks.push(lines.join("\n"));
                current = None;
            }
            Some(lines) => lines.push(line),
            None => {}
        }
    }
    blocks
}

#[test]
fn every_toml_example_of_the_ocr_guide_loads() {
    let blocks = toml_blocks(DOC);
    assert!(blocks.len() >= 5, "found {} toml blocks", blocks.len());
    for (i, block) in blocks.iter().enumerate() {
        let cfg = Config::load_text(block, "docs/ocr.md")
            .unwrap_or_else(|e| panic!("block {i} does not load: {e}\n{block}"));
        assert!(!cfg.providers.is_empty(), "block {i} declares no provider");
        for provider in &cfg.providers {
            for model in &provider.models {
                let prefix = model.id.split_once('/').map(|(p, _)| p);
                assert_eq!(
                    prefix,
                    Some(provider.name.as_str()),
                    "block {i}: model '{}' sits under provider '{}'",
                    model.id,
                    provider.name
                );
            }
        }
    }
}
