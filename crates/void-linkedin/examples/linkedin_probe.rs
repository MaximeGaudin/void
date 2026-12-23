//! Check a cookies file against LinkedIn without touching void's store:
//! `cargo run -p void-linkedin --example linkedin_probe -- <cookies> [dir]`.
//!
//! Makes seven requests: the profile, the three lists of conversations, one
//! conversation, the posts and the received invitations, then the comments of a post. With `dir`, saves
//! the shape of the responses there, without their content, to refresh
//! `tests/fixtures/voyager`.
//!
//! `linkedin_probe <cookies> --get '/voyager/api/...'` prints the shape of any
//! address instead, to look for what replaces a retired one.

use void_linkedin::voyager::{Category, VoyagerClient};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let file = args
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("usage: linkedin_probe <cookies> [dir | --get <path>]"))?;
    let client = VoyagerClient::from_file(file.as_ref())?;
    match (args.get(2).map(String::as_str), args.get(3)) {
        (Some("--get"), Some(path)) => {
            let (status, response) = client.explore(path).await?;
            println!("HTTP {status}");
            let shape = VoyagerClient::shape_of(&response);
            println!("{}", serde_json::to_string_pretty(&shape)?);
            return Ok(());
        }
        (Some(dir), _) => {
            std::fs::create_dir_all(dir)?;
            client.capture_shapes(dir.as_ref()).await;
        }
        _ => {}
    }

    let me = client.me().await?;
    println!("Logged in as {}", me.name());
    let mut first = None;
    for category in [Category::Primary, Category::Secondary, Category::Archived] {
        let page = client.conversations(me.id(), category, None).await?;
        println!("{category:?}: {} conversations", page.elements.len());
        first = first.or(page.elements.into_iter().next());
    }
    if let Some(c) = first {
        let now = chrono::Utc::now().timestamp_millis();
        let page = client.messages_before(&c.entity_urn, now).await?;
        println!("First conversation: {} messages", page.elements.len());
    }
    let posts = client.posts(me.id(), 0, None).await?;
    println!("{} posts and reposts", posts.elements.len());
    // Known from other clients only: the rest is worth reading without them.
    match client.invitations(0).await {
        Ok(page) => println!("{} invitations", page.elements.len()),
        Err(e) => println!("Invitations: {e}"),
    }
    if let Some(post) = posts.elements.iter().max_by_key(|p| p.comment_count()) {
        let page = client
            .comments(&post.social_detail.dash_entity_urn, 0)
            .await?;
        println!("Most commented: {} comments read", page.elements.len());
    }
    match client.api_report().await.warning() {
        Some(warning) => println!("⚠ {warning}"),
        None => println!("LinkedIn's API is as expected."),
    }
    Ok(())
}
