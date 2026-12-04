//! Release tooling for the updater (not shipped).
//!
//!   cargo run --release --example sign_update -- keygen
//!       Prints a new key pair. Put the public key in `src/update.rs` and keep the
//!       private key secret (GitHub secret `CLIPZERO_UPDATE_KEY`, plus an offline backup).
//!
//!   cargo run --release --example sign_update -- manifest <installer.exe> <version> <download url> <release page> <notes file> <out.json>
//!       Writes a signed update manifest. Reads the private key from `CLIPZERO_UPDATE_KEY`.

use clipzero::{
    cloud::{hex, sha256},
    update,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let (private, public) = update::generate_key().expect("key generation");
            println!("public key (src/update.rs PUBLIC_KEY):\n{}\n", hex(&public));
            println!("private key (keep secret):\n{}", hex(&private));
        }
        Some("manifest") if args.len() == 7 => {
            let [_, installer, version, url, page, notes, out] = &args[..] else { unreachable!() };
            let key = std::env::var("CLIPZERO_UPDATE_KEY").expect("CLIPZERO_UPDATE_KEY is not set");
            let key: Vec<u8> = (0..key.trim().len()).step_by(2).map(|i| u8::from_str_radix(&key.trim()[i..i + 2], 16).expect("hex key")).collect();
            let digest = hex(&sha256(&std::fs::read(installer).expect("read installer")));
            let signature = update::sign(&key, &sha256(&update::signed_message(version, &digest))).expect("sign");
            let notes = std::fs::read_to_string(notes).unwrap_or_default();
            let json = serde_json::json!({
                "version": version, "url": url, "sha256": digest, "signature": hex(&signature), "notes": notes.trim(), "page": page,
            });
            std::fs::write(out, serde_json::to_string_pretty(&json).unwrap()).expect("write manifest");
            println!("wrote {out} for {version} (sha256 {digest})");
        }
        _ => {
            eprintln!("usage: sign_update keygen | manifest <installer> <version> <url> <page> <notes file> <out.json>");
            std::process::exit(2);
        }
    }
}
