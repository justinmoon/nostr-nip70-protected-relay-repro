use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use secp256k1::{Keypair, Secp256k1};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

// NIP-01 event (subset) + NIP-70 protected tag support (["-"]).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct NostrEvent {
    id: String,
    pubkey: String,
    created_at: u64,
    kind: u64,
    tags: Vec<Vec<String>>,
    content: String,
    sig: String,
}

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Args {
    /// Relay URL(s) to probe, e.g. wss://nos.lol
    #[arg(long, value_delimiter = ',', num_args = 0..)]
    relays: Vec<String>,

    /// Probe the default set (Damus, Primal, nos.lol, plus one known-accepting relay).
    #[arg(long)]
    all: bool,

    /// Optional hex-encoded 32-byte secret key. If omitted, a random key is used.
    #[arg(long, env = "NOSTR_SECRET_KEY")]
    sk: Option<String>,

    /// Seconds to wait for an OK reply per publish attempt.
    #[arg(long, default_value_t = 8)]
    timeout_secs: u64,

    /// Also try kind 443 (MLS key package). Always tries kind 1.
    #[arg(long, default_value_t = true)]
    kind_443: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    // rustls 0.23 requires a process-wide CryptoProvider (ring or aws-lc-rs).
    // Some dependency stacks end up with neither feature enabled by default, so install explicitly.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    let args = Args::parse();

    let relays = if args.all {
        vec![
            "wss://relay.damus.io".to_string(),
            "wss://relay.primal.net".to_string(),
            "wss://nos.lol".to_string(),
            // A relay that has (historically) accepted protected kind 443 publishes in practice.
            "wss://nostr-pub.wellorder.net".to_string(),
        ]
    } else if !args.relays.is_empty() {
        args.relays.clone()
    } else {
        return Err(anyhow!(
            "provide --relays wss://... or use --all for the default set",
        ));
    };

    let (kp, pubkey_hex) = load_or_generate_keypair(args.sk.as_deref())?;
    println!("pubkey: {pubkey_hex}");
    println!(
        "Note: NIP-70 'protected' is indicated via a tag: [\"-\"] (single dash)."
    );

    for relay in relays {
        println!("\n== Relay: {relay}");
        match probe_relay(&relay, &kp, &pubkey_hex, args.timeout_secs, args.kind_443).await {
            Ok(()) => {}
            Err(e) => {
                println!("error: {e:#}");
            }
        }
    }

    Ok(())
}

fn load_or_generate_keypair(sk_hex: Option<&str>) -> Result<(Keypair, String)> {
    let secp = Secp256k1::new();
    let sk_bytes = if let Some(sk_hex) = sk_hex {
        let b = hex::decode(sk_hex).context("failed to hex-decode --sk / NOSTR_SECRET_KEY")?;
        if b.len() != 32 {
            return Err(anyhow!("secret key must be 32 bytes hex"));
        }
        b
    } else {
        let mut b = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut b);
        b.to_vec()
    };

    let kp = Keypair::from_seckey_slice(&secp, &sk_bytes).context("invalid secret key")?;
    let pubkey = kp.public_key().x_only_public_key().0.serialize();
    Ok((kp, hex::encode(pubkey)))
}

fn build_event(
    kp: &Keypair,
    pubkey_hex: &str,
    kind: u64,
    content: &str,
    tags: Vec<Vec<String>>,
) -> Result<NostrEvent> {
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock before unix epoch")?
        .as_secs();

    // NIP-01 id = sha256(json([0, pubkey, created_at, kind, tags, content]))
    let preimage = json!([0, pubkey_hex, created_at, kind, tags, content]);
    let preimage_str = serde_json::to_string(&preimage).context("serialize preimage")?;
    let id_bytes = Sha256::digest(preimage_str.as_bytes());
    let id_hex = hex::encode(id_bytes);

    let secp = Secp256k1::new();
    let sig = secp.sign_schnorr(id_bytes.as_slice(), kp);
    let sig_hex = hex::encode(sig.as_ref());

    Ok(NostrEvent {
        id: id_hex,
        pubkey: pubkey_hex.to_string(),
        created_at,
        kind,
        tags,
        content: content.to_string(),
        sig: sig_hex,
    })
}

async fn probe_relay(
    relay: &str,
    kp: &Keypair,
    pubkey_hex: &str,
    timeout_secs: u64,
    kind_443: bool,
) -> Result<()> {
    let (ws, _resp) = connect_async(relay)
        .await
        .with_context(|| format!("connect failed to {relay}"))?;
    let (mut write, mut read) = ws.split();

    let mut saw_auth = false;
    let timeout = Duration::from_secs(timeout_secs);

    // Drain any initial frames quickly (some relays emit NOTICE).
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        while let Some(Ok(msg)) = read.next().await {
            if msg.is_text() {
                let t = msg.to_text().unwrap_or("");
                if t.contains("\"AUTH\"") {
                    saw_auth = true;
                }
                // Don't spam; just stop after first frame.
                break;
            }
        }
    })
    .await;

    // Always probe kind 1.
    probe_kind(
        relay,
        1,
        &mut write,
        &mut read,
        kp,
        pubkey_hex,
        &mut saw_auth,
        timeout,
    )
    .await?;

    if kind_443 {
        probe_kind(
            relay,
            443,
            &mut write,
            &mut read,
            kp,
            pubkey_hex,
            &mut saw_auth,
            timeout,
        )
        .await?;
    }

    println!("AUTH challenge observed: {saw_auth}");
    Ok(())
}

async fn probe_kind(
    relay: &str,
    kind: u64,
    write: &mut (impl SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin),
    read: &mut (impl StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
              + Unpin),
    kp: &Keypair,
    pubkey_hex: &str,
    saw_auth: &mut bool,
    timeout: Duration,
) -> Result<()> {
    let content = format!("nip70 repro kind={kind} relay={relay}");

    let unprotected = build_event(kp, pubkey_hex, kind, &content, vec![])?;
    let protected = build_event(
        kp,
        pubkey_hex,
        kind,
        &content,
        vec![vec!["-".to_string()]],
    )?;

    let unprotected_res = publish_and_wait_ok(write, read, &unprotected, saw_auth, timeout).await;
    print_ok("unprotected", kind, &unprotected.id, &unprotected_res);

    let protected_res = publish_and_wait_ok(write, read, &protected, saw_auth, timeout).await;
    print_ok("protected", kind, &protected.id, &protected_res);

    Ok(())
}

fn print_ok(label: &str, kind: u64, id: &str, res: &Result<(bool, String)>) {
    match res {
        Ok((ok, msg)) => {
            println!("{label} kind={kind} id={id}: OK={ok} msg={msg:?}");
        }
        Err(e) => {
            println!("{label} kind={kind} id={id}: error: {e:#}");
        }
    }
}

async fn publish_and_wait_ok(
    write: &mut (impl SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin),
    read: &mut (impl StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
              + Unpin),
    ev: &NostrEvent,
    saw_auth: &mut bool,
    timeout: Duration,
) -> Result<(bool, String)> {
    let msg = serde_json::to_string(&json!(["EVENT", ev])).context("serialize EVENT msg")?;
    write.send(Message::Text(msg)).await.context("send EVENT")?;

    // Wait for OK for this event. Also watch for AUTH frames; we only report that we saw them.
    let fut = async {
        while let Some(m) = read.next().await {
            let m = m.context("ws read")?;
            let text = match m {
                Message::Text(t) => t,
                Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => return Err(anyhow!("ws closed")),
                _ => continue,
            };

            let v: serde_json::Value =
                serde_json::from_str(&text).unwrap_or_else(|_| json!({"_raw": text}));
            if let Some(arr) = v.as_array() {
                if arr.first().and_then(|x| x.as_str()) == Some("AUTH") {
                    *saw_auth = true;
                    // This repro intentionally does not attempt full NIP-42 login, since the issue
                    // we're demonstrating is: relays reject protected events without any AUTH flow.
                    continue;
                }
                if arr.first().and_then(|x| x.as_str()) == Some("OK") {
                    let id = arr.get(1).and_then(|x| x.as_str()).unwrap_or("");
                    if id == ev.id {
                        let ok = arr.get(2).and_then(|x| x.as_bool()).unwrap_or(false);
                        let msg = arr
                            .get(3)
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        return Ok((ok, msg));
                    }
                }
            }
        }
        Err(anyhow!("no reply from relay"))
    };

    tokio::time::timeout(timeout, fut)
        .await
        .context("timed out waiting for relay response")?
}
