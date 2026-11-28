//! Searches a live slskd and prints the best folders. Run with `SLSKD_SERVER`, `SLSKD_USERNAME`
//! and `SLSKD_PASSWORD` set: `cargo run -p soulseek --example search -- "artist album"`.

use std::time::Duration;

use soulseek::{Client, Format, Login, SearchState, folders};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let client = Client::new(Login {
        server: env("SLSKD_SERVER"),
        username: env("SLSKD_USERNAME"),
        password: env("SLSKD_PASSWORD"),
    });
    println!("connected to Soulseek: {}", client.check().await?);
    let text = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "jane remover frailty".into());
    let id = client.start_search(&text).await?;
    let search = loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let search = client.search(&id).await?;
        if search.state() != SearchState::Searching {
            break search;
        }
    };
    let found = folders(&search.responses);
    println!(
        "{} answers, {} folders",
        search.responses.len(),
        found.len()
    );
    for folder in found.iter().take(5) {
        let format = match folder.format {
            Format::Lossless {
                bit_depth,
                sample_rate,
            } => {
                format!(
                    "{} {:?}bit {:?}Hz",
                    folder.extension, bit_depth, sample_rate
                )
            }
            Format::Lossy { bitrate } => format!("{} {:?}kbps", folder.extension, bitrate),
        };
        println!(
            "{:>5}  {:<40} {:<22} {:>2} tracks {:>5} MB  free:{} queue:{}",
            folder.score(),
            folder.name().chars().take(40).collect::<String>(),
            format,
            folder.audio().count(),
            folder.size() / 1_000_000,
            folder.peer.free_slot,
            folder.peer.queue,
        );
    }
    client.forget_search(&id).await?;
    let downloads = client.downloads().await?;
    println!("{} downloads held by slskd", downloads.len());
    Ok(())
}
