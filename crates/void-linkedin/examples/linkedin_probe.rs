//! Check a cookies file against LinkedIn without touching void's store:
//! `cargo run -p void-linkedin --example linkedin_probe -- <cookies file> [dir]`.
//!
//! Makes three requests: the profile, the inbox and one conversation. With
//! `dir`, saves the shape of the responses there, without their content, to
//! refresh `tests/fixtures/voyager`.

use void_linkedin::voyager::VoyagerClient;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let file = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: linkedin_probe <cookies file>"))?;
    let client = VoyagerClient::from_file(file.as_ref())?;
    if let Some(dir) = std::env::args().nth(2) {
        std::fs::create_dir_all(&dir)?;
        client.capture_shapes(dir.as_ref()).await;
    }
    let me = client.me().await?;
    println!("Logged in as {}", me.name());

    let page = client.conversations(me.id(), None).await?;
    println!("{} conversations on the first page:", page.elements.len());
    for c in &page.elements {
        let name = c.display_name(me.id()).unwrap_or_else(|| "?".into());
        let unread = if c.read == Some(false) {
            " (unread)"
        } else {
            ""
        };
        println!("  {name}{unread}");
    }

    if let Some(c) = page.elements.first() {
        let now = chrono::Utc::now().timestamp_millis();
        let messages = client.messages_before(&c.entity_urn, now).await?;
        println!(
            "Read {} messages of the first conversation, {} with text.",
            messages.elements.len(),
            messages
                .elements
                .iter()
                .filter(|m| m.text().is_some())
                .count()
        );
    }
    match client.api_report().await.warning() {
        Some(warning) => println!("⚠ {warning}"),
        None => println!("LinkedIn's API is as expected."),
    }
    Ok(())
}
