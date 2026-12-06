//! `verify <public-key-base64> <file> <file.sig>`: exit 0 only when the signature over the
//! file verifies with the key (base64 of the minisign public key text, as `tauri.conf.json`
//! holds it). Used by the publish scripts to check every `.sig` before upload.
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [key, file, sig] = args.as_slice() else {
        eprintln!("usage: verify <public-key-base64> <file> <file.sig>");
        return ExitCode::from(2);
    };
    let data = match std::fs::read(file) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{file}: {e}");
            return ExitCode::from(2);
        }
    };
    let sig_text = match std::fs::metadata(sig).and_then(|m| {
        if m.len() > xshell_release::SIG_MAX {
            Err(std::io::Error::other("the signature file is too long"))
        } else {
            std::fs::read_to_string(sig)
        }
    }) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{sig}: {e}");
            return ExitCode::from(1);
        }
    };
    match xshell_release::verify(key, &data, &sig_text) {
        Ok(()) => {
            println!(
                "{file}: signature verified (key {})",
                xshell_release::key_id(key).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{file}: {e}");
            ExitCode::from(1)
        }
    }
}
