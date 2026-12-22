//! Log hygiene of image rescaling (ADR 031): neither the image received nor
//! the one sent appears in the logs, whether it was rescaled or refused by
//! the decoder. Alone in its binary, see `common::logs`.

// Test pictures: colours may wrap.
#![allow(clippy::cast_possible_truncation)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use lumen_providers::{http, Registry};
use lumen_server::config::Config;
use lumen_server::image_rescale::ImageRescale;
use serde_json::{json, Value};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "current_thread")]
async fn images_are_never_logged() {
    let (buffer, _guard) = common::logs::capture();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "x", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{ "index": 0, "finish_reason": "stop",
                          "message": { "role": "assistant", "content": "ok" } }]
        })))
        .mount(&upstream)
        .await;
    let cfg = Config::load_text(
        &format!(
            "[image_rescale]\nenabled = true\n[[providers]]\nname = \"openai\"\nkind = \"openai\"\n\
             base_url = \"{}/v1\"\n[[providers.models]]\nid = \"openai/m\"\ncapabilities = [\"chat\"]\n\
             modalities = [\"text\", \"image\"]\nimage_max_side = 128\n",
            upstream.uri()
        ),
        "test",
    )
    .unwrap();
    let mut specs = cfg.provider_specs();
    specs[0].api_key = Some("k".to_owned());
    let registry = Registry::build(specs, http::build_client(), Duration::from_secs(300)).unwrap();
    let state = common::base_state(Arc::new(registry)).with_image_rescale_cell(Arc::new(
        ArcSwap::from_pointee(ImageRescale::from_config(&cfg)),
    ));
    let base = common::spawn_state(state, 10 << 20).await;

    let mut png = Vec::new();
    image::RgbImage::from_fn(300, 200, |x, y| {
        image::Rgb([x as u8, y as u8, (x ^ y) as u8])
    })
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .unwrap();
    let broken = png[..png.len() / 2].to_vec();
    let mut images = Vec::new();
    for bytes in [png, broken] {
        let payload = STANDARD.encode(bytes);
        let resp = reqwest::Client::new()
            .post(format!("{base}/v1/chat/completions"))
            .json(
                &json!({ "model": "openai/m", "messages": [{ "role": "user", "content": [
                { "type": "image_url",
                  "image_url": { "url": format!("data:image/png;base64,{payload}") } }] }] }),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        images.push(payload);
    }
    for request in upstream.received_requests().await.unwrap() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let url = &body["messages"][0]["content"][0]["image_url"]["url"];
        images.push(url.as_str().unwrap().split_once(',').unwrap().1.to_owned());
    }
    assert_eq!(images.len(), 4);

    let logs = common::logs::text(&buffer);
    assert!(!logs.is_empty(), "the capture works");
    for payload in images {
        // The start is a header common to all PNGs: look further in too.
        assert!(!logs.contains(&payload[..16]));
        assert!(!logs.contains(&payload[200..232]));
    }
}
