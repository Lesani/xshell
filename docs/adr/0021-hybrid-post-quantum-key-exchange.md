# Ring sessions get a hybrid post-quantum key exchange

Status: accepted (2026-12-04). Mario asked for it after the NSA advisory of 2026-12-02 ("accelerate the move to post-quantum cryptography"). The advisory reports no break of X25519 or Ed25519; the risk addressed here is that traffic recorded today is decrypted once a quantum computer exists. Reviewed by Sol (`/scratch/pq/sol1/findings.md`); Mario chose the two-release cutover and sessions first on 2026-12-04.

Every encrypted channel of xshell agrees its keys with X25519 only: Ring sessions (`Noise_IK_25519_ChaChaPoly_BLAKE2s`, ADR-0005), pairing (`Noise_XXpsk3_…`) and sealed pushes (`Noise_X_…`, ADR-0011). Terminal contents, including what people type, cross the Relay inside sessions, so anyone who stores that traffic (the Relay operator, the hosting provider, a tap) could read it later. This ADR covers **sessions**, which carry that traffic. Pairing and push get their own ADRs (see "Not covered"). Signatures (Ed25519: Roster, member keys, Relay and gateway tokens) are only at risk from an attacker who has a quantum computer at the time of the attack, so they are out of scope.

## Decision

A session handshake keeps its X25519 Noise pattern and additionally runs **ML-KEM-768** (FIPS 203). The ML-KEM shared secret enters Noise as a pre-shared key, so the session keys depend on both: a recorded session can only be read by breaking X25519 **and** ML-KEM-768.

### Session profile v2

- Pattern `Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`, prologue `"xshell-noise-v2\n"` followed by the v1 fields and then `SHA-256(ek)`, envelope header version 2.
- **HS1:** `header ‖ ek ‖ noise message 1`, `ek` exactly 1184 bytes. The initiator makes a fresh ML-KEM key pair from OS entropy for every attempt; the decapsulation key lives only in memory for that attempt and is never stored.
- **HS2:** `header ‖ ct ‖ noise message 2`, `ct` exactly 1088 bytes. The responder first reads and authorizes HS1 as today (Roster, role, Freshness); an unknown or refused sender still gets silence. Then it checks `ek` (FIPS 203 encapsulation-key check), encapsulates, sets PSK slot 2 and writes message 2. An authorized role refusal is written the same way, so a refusal also carries `ct`. The initiator decapsulates `ct`, sets slot 2 and reads message 2.
- **PSK:** `SHA-256("xshell-pq-psk-v1\n" ‖ "session" ‖ ss ‖ SHA-256(ek) ‖ ct)`, `ss` 32 bytes. Binding `ek` and `ct` makes the key commit to the exact KEM transcript. A swapped or altered `ct` makes message 2 fail its AEAD check; nothing in `ct` or the decapsulation result is trusted before that check succeeds.
- **DATA** is unchanged apart from the header version. The negotiated version is part of the session object: DATA with another header version is dropped before any state is used.
- Parsing is strict: exact prefix widths, exact total lengths, the version checked before a handshake state is consumed.
- Noise ephemerals of the new profile that are low-order points (X25519 all-zero output) are refused.
- Every attempt gets a fresh SID, Noise state and KEM key pair, and a timestamp that rises per peer across both versions. One Freshness fence covers incoming HS1 of both versions.
- KEM, combiner and PSK intermediates the code owns are wiped on every exit. snow copies the PSK into its own state; that copy lives as long as the handshake, as the DH secrets already do.

### Cutover: two releases, no fallback

- **Release A** (with this ADR): every session responder *accepts* both v1 and v2 HS1 (today only Daemons answer sessions, a Desktop's through its own Daemon; the Mobile only opens them), and every Desktop and Mobile still *opens* v1 as initiator. There is no fallback logic: nothing decides between versions at run time, so a Relay has nothing to steer.
- **Release B**, once Mario confirms that his Hosts and phones all run A: every initiator opens v2 only; every responder refuses v1 (silence, as for any unparseable envelope). A B device talks to an A device over v2, because A accepts it.
- A machine still older than A when B ships cannot reach a B device over the Ring. It is updated over SSH or with the install script from `get.xshell.sh`, as for any other machine the Ring cannot reach; the B release notes say so.
- No per-peer version memory, no version hint from the Relay, no retry with v1 after a failure.

### Library

`aws-lc-rs` (`kem::ML_KEM_768`), pinned to the version the TLS step already links (1.19.0, through `rustls`). One native crypto library serves TLS and the KEM on every target (musl, MSVC, macOS, iOS app and extension, Android ABIs). It is a FIPS 203 implementation, not a FIPS-validated module in these builds. Tests: the NIST ACVP ML-KEM-768 vectors (key generation, encapsulation, decapsulation including implicit rejection), negative vectors (bad widths, bad `ek`, swapped `ct`, mixed versions, DATA with the wrong version), and golden v2 handshakes in `testdata/ring/`; the v1 goldens stay until release B removes v1.

## What it protects

- The contents of a v2 session (all DATA, and the HS2 payload) against an attacker who records it now and breaks X25519 later.
- Not the HS1 payload or the identities in it: Noise IK encrypts the initiator's static key and timestamp before the PSK enters, so a future X25519 break reveals who connected to whom and when. The Relay knows routing and timing anyway.
- Not post-quantum authentication: an attacker who can break X25519 *while* a session is set up can impersonate a peer. Authentication stays X25519 static keys bound to the signed Roster, which is enough against record-now-decrypt-later.
- Not a compromised endpoint.

## Not covered (follow-up ADRs)

- **Pairing.** The live path for computers is the eight-word Device Code (`ring/device_code.rs`, adoption), not the legacy 10-byte pair code, and both must be handled. QR JSON `v:2` already means an anchored offer, so the crypto profile needs its own field. `XXpsk3` mixes the PSK too late to protect message 2 (Ring id, name, static keys); the follow-up should use `XXpsk2` with the combined PSK and a profile chosen by the invitation, never by the Relay.
- **Push.** A per-Daemon push PSK needs a key selector the iOS Notification Service Extension can use before opening, a wrapped key record per Daemon and generation, and a rule that a PSK only travels over a v2 session. The alternative to weigh is a static per-Mobile ML-KEM seal key with a smaller largest bucket: `1+96+1024+1088` bytes fits under today's 3072-character seal cap, a 2048-byte bucket does not.

## Considered Options

- **snow's `hfs` patterns (Kyber1024 inside Noise).** Rejected: pre-standard Kyber, not ML-KEM, and an optional, little-used snow path.
- **Encapsulating to a static ML-KEM key in the Roster.** Rejected for sessions: no forward secrecy for the post-quantum part, and every member entry would grow by 1184 bytes in a signed chain.
- **Mixing the ML-KEM secret in after the handshake (rekey).** Rejected: snow exposes no chaining key.
- **Open v2, fall back to v1 for peers never seen at v2, remember peers.** Rejected after review: no answer is not evidence of v1, so a Relay that drops every v2 HS1 keeps two v2-capable devices on v1 for the whole transition; the memory adds persistent state with restart, reinstall and recovery rules.
- **One release that speaks only v2.** Rejected: Hosts are updated over Ring sessions, so a v2-only Desktop could no longer update a v1 Host.
- **`libcrux-ml-kem`.** Formally verified portable Rust, but a second crypto implementation next to aws-lc, which every networking build already links for TLS.
- **Post-quantum signatures (ML-DSA) now.** Deferred: no record-now risk. The Roster and token formats get an algorithm field when they next change.

## Consequences

- HS1 grows by 1184 bytes and HS2 by 1088, well under the 64 KiB envelope limit; DATA does not grow. Each session costs one ML-KEM key generation, encapsulation and decapsulation (tens of microseconds).
- The Relay is unchanged: it carries envelopes and never reads them.
- Between A and B sessions stay v1, as today. From B on, no session can be downgraded.
- The Mobile must repin `xshell-protocol` (all its dependency entries and the lockfile) and rebuild the app and the extension from the matching core.
- Added with xshell #132 (no wire change, both versions alike): a responder retires a session on confirmation, not at the next HS1. It keeps the peer's live session while it answers a new HS1; the new session is a candidate until the peer's first authenticated DATA on it, which hands it to the Daemon and ends the old one. A candidate unconfirmed after its lifetime (`candidate_timeout`, 30 s) expires with an authenticated CLOSE on it, so an initiator that did install it reopens; a newer HS1 replaces it, and an HS1 reusing one of the peer's session ids gets no answer. A lost or unqueued HS2 therefore costs only the candidate. A Relay `error` that names the peer still ends both, since it does not say which envelope it refused.
