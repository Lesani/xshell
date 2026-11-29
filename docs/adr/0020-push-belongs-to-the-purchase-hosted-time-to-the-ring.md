# Push belongs to the purchase, Hosted time to the Ring, and a phone proves itself with the Roster

Status: accepted (2026-11-29). Supersedes the sentence "one subscription covers the whole Ring" of ADR-0006 and its rule that a purchase moves between Rings once per 30 days.

ADR-0006 let one purchase cover a whole Ring: the Push Gateway signed an entitlement token, the Relay handed it to every device, and any holder could register any phone with it. So one purchase could serve phones of unrelated Rings, and whoever held the token could pass it on. The Relay's source is open and nobody may get push or Hosted routing from it without paying or being granted, so the unit of entitlement changes:

- **Push belongs to the purchase.** It covers the buyer's phones on that store, in whichever Ring each one is. A phone on the other store needs its own Subscription. The stores name no account to us, only a purchase, so a silent fuse of 10 phones per purchase bounds a copied receipt. The fuse is not a plan limit and is not shown anywhere.
- **Hosted time belongs to the Ring.** Each paid period is credited once and stays where it was credited: to the Ring of the first phone of the purchase that asks once the period exists (the stores name no buying phone and renew shortly before a period starts, so this is as close as "the Ring the phone is in when the period starts" can be observed). Nothing moves afterwards: a phone that changes Ring takes the next period with it, and time on a deleted Ring is lost. The project repairs single cases by hand with a Grant; the apps do not mention it.
- **A phone proves itself.** Every registration is signed with the phone's own key and carries the Ring's Roster. A Ring id is derived from its founder's key and the Roster is a signed chain, so the gateway verifies membership itself and trusts no Relay. The gateway keeps the newest Roster it has seen for each Ring and refuses older ones; a removed phone therefore lasts until a current one next registers.
- **Grants.** A phone grant names one phone by its support ID (its public key). A Ring grant names a Ring and covers every phone that proves membership; it is for the project's own Rings and trusted testers. Both have a tier and an end date. A Hosted phone grant credits the Ring it is first used in until it ends; another Ring needs another grant.
- **What counts as paid.** The free trial and store promo or offer codes count. Play test purchases and App Store sandbox (TestFlight) purchases do not; testers get a Grant. Family Sharing is off on the products.
- **Enforcement.** The Hosted Relay checks Hosted time as soon as Grants work, before the store products exist. Until they exist, a Ring without Hosted time is told that the Relay needs a Subscription and that no plan is available; the apps address a paying customer and do not point to self-hosting.

## Considered Options

- **Keep one purchase per Ring and add a cap.** Rejected: the shared token stays a bearer credential, and one fee still covers both stores.
- **A cap on phones as a plan rule (3 or 5).** Rejected: the owner wants "the account's devices" without a visible number. The stores allow no push to an account, only to a device, so a count is unavoidable, but only as a fuse.
- **A Hosted purchase unlocks every Ring its phones are in.** Rejected: with the fuse, one fee could unlock ten Rings.
- **A Hosted purchase bound to one Ring and movable once per 30 days** (ADR-0006). Replaced: crediting each period once needs no cooldown and cannot be rotated.
- **A grant claimed by the first phone that asks, or passed on inside the Ring by token.** Rejected: a Ring id is no secret, and a token can be handed on.
- **Enforce only when the products can be bought.** Rejected: nobody but the project uses the Hosted Relay yet, and testers are granted by hand.

## Consequences

- The entitlement token remains only as the Hosted Relay's routing pass; it no longer registers a phone for push. Any phone of the Ring may renew that pass with it, for the Ring it was credited to; that needs no purchase of its own.
- The gateway gains state per Ring (the newest Roster seen) and per purchase (its phones, its credited periods), and runs the Roster chain rules that the Relay already runs.
- A token already on a Relay lasts until its own expiry (at most 7 days) after a refund or a removed Grant.
