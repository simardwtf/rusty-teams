# Phone Account Choice Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The owner picks the VoIP.ms sub account, default number and SIP server; nothing is picked for him.

**Architecture:** `phone-voipms` reads sub accounts and number routes (types in `phone-core`). The rules (what is missing, what to warn) are pure functions in `app-state`. The `app` phone worker and views use them.

**Tech Stack:** Rust, GPUI, existing crates. No new dependency, no database migration.

**Spec:** `docs/specs/2026-12-23-phone-account-choice-design.md`

**Domain skills:** engineer

## Global Constraints

- The `password` field of `getSubAccounts` is never deserialized, logged, stored or put in a struct.
- Nothing is preselected on a new or upgraded install; demo mode is the only exception (`100000_demo`, the demo own number).
- TLS with mandatory SRTP, unchanged. All API calls added are read-only.
- Texts: English and German; the other locale files get the English text (`cargo test -p app-base ui_locale` passes).
- No real account data in tests, logs or screenshots. Never use the owner's keyring, phone database or running apps.
- `cargo fmt -p <package>`, never `--all`. Branch `phone-account-choice`.

## Review Focus

1. A saved sub account or number that no longer exists: calls stay off and say which is missing; no fallback to another. (Tasks 2, 3)
2. The lists fail to load (offline, IP not allowed): saved choices stay, calls still start from them, the error shows. (Tasks 3, 4)
3. Switching the sub account: the old SIP password leaves the keyring, and the new one is never registered with the old password. (Task 3)
4. A default number with SMS off (toll-free): New message preselects nothing; texting from the other numbers works. (Task 4)
5. A number routed to a ring group or menu: no false "will not ring here" warning. (Task 2)

---

### Task 1: Read sub accounts and number routes

**Review:** per-task — security

**Files:**
- Modify: `crates/phone-core/src/provider.rs`, `crates/phone-core/src/lib.rs`, `crates/phone-voipms/src/{client.rs,wire.rs,errors.rs}`
- Test: `crates/phone-voipms/tests/client.rs`

**Interfaces — Produces:**
```rust
// phone-core, both Debug + Clone + PartialEq + Eq
pub struct SipAccount { pub username: String, pub description: String, pub encrypted: Option<bool> }
pub struct NumberRoute { pub e164: PhoneNumber, pub pop: String, pub sip_username: Option<String> }
// phone-voipms
impl VoipMsClient {
    pub async fn sip_accounts(&self) -> Result<Vec<SipAccount>, ProviderError>; // getSubAccounts
    pub async fn number_routes(&self) -> Result<Vec<NumberRoute>, ProviderError>; // getDIDsInfo
}
```
`username` = `accounts[].account`; `encrypted` = `sip_traffic` (`"1"`/`1`/`true` → `Some(true)`, `"0"`/`0`/`false` → `Some(false)`, absent → `None`). `sip_username` follows the existing `account:<user>` rule.

- [ ] **Step 1: Failing tests** against the existing stub:
  - `sub_accounts_are_read_and_the_password_is_dropped`: a row with `"account":"100000_demo","description":"Desk","sip_traffic":"1","password":"do-not-keep"`; assert the three fields and `!format!("{accounts:?}").contains("do-not-keep")`.
  - `no_subaccount_is_an_empty_list`: status `no_subaccount` → `Ok(vec![])`.
  - `number_routes_carry_the_point_of_presence`: `pop:"5"`, `routing:"account:100000_demo"` and a `grp:` row → `sip_username` `None`.
- [ ] **Step 2:** `cargo test -p phone-voipms` fails to compile.
- [ ] **Step 3:** Implement; add `no_subaccount` to the `Status::Empty` arm in `errors.rs`.
- [ ] **Step 4:** `cargo test -p phone-voipms` passes.
- [ ] **Step 5:** Commit `feat(phone): read VoIP.ms sub accounts and number routes`.

### Task 2: Settings and rules

**Review:** per-task — persisted format

**Files:**
- Modify: `crates/app-state/src/phone/{settings.rs,mod.rs}`
- Create: `crates/app-state/src/phone/account_choice.rs`

**Interfaces — Consumes:** `SipAccount`, `NumberRoute` (Task 1). **Produces:**
```rust
// settings.rs
pub const SUB_ACCOUNT: &str = "sub_account";
pub const DEFAULT_NUMBER: &str = "default_number";
// PhoneSettings gains
pub sub_account: Option<String>,
pub default_number: Option<String>, // E.164
// account_choice.rs
pub enum Missing { SubAccount, Number, Server }
/// First that applies, in this order. A number not in `numbers` counts as not chosen.
pub fn missing(s: &PhoneSettings, numbers: &[ProviderNumber]) -> Option<Missing>;
pub fn default_number<'a>(s: &PhoneSettings, numbers: &'a [ProviderNumber]) -> Option<&'a ProviderNumber>;
pub enum Warning { RoutedElsewhere { account: String }, ServerElsewhere { pop: String }, EncryptionOff }
pub fn warnings(s: &PhoneSettings, accounts: &[SipAccount], routes: &[NumberRoute], server_pop: Option<&str>) -> Vec<Warning>;
```
Both new values are trimmed, blank = `None`, saved as `""` when `None` (like `sip_server`), and part of `engine_differs`.

- [ ] **Step 1: Failing tests:**
  - `the_choices_round_trip_and_restart_calls`: save/load both; blank loads `None`; `engine_differs` true for a change of either.
  - `missing_reports_the_first_gap`: empty → `SubAccount`; sub account only → `Number`; a number not in the list → `Number`; both valid, no server → `Server`; all → `None`.
  - `only_a_direct_route_to_another_account_warns`: `Some("100000_other")` → `RoutedElsewhere`; `None` (ring group) → none.
  - `warnings_cover_server_and_encryption`: route pop `"5"`, `server_pop` `Some("9")` → `ServerElsewhere { pop: "5" }`; `encrypted: Some(false)` → `EncryptionOff`; `None` pop or empty lists → none.
- [ ] **Step 2:** `cargo test -p app-state account_choice` and `-p app-state phone::settings` fail.
- [ ] **Step 3:** Implement. **Step 4:** both pass, and `cargo test -p app-state phone`.
- [ ] **Step 5:** Commit `feat(phone): store the chosen sub account and number`.

### Task 3: Calls use the choices

**Review:** per-task — security

**Files:**
- Modify: `crates/app/src/phone/{worker.rs,mod.rs}`, `crates/app-state/src/phone/credentials.rs`

**Interfaces — Consumes:** Tasks 1, 2. **Produces:**
```rust
// credentials.rs
pub fn sip_entry(account: &str, username: &str) -> String; // the keyring entry SecretStore::delete takes
// app/phone
pub(super) struct Choices { pub accounts: Vec<SipAccount>, pub routes: Vec<NumberRoute>, pub servers: Vec<SipServer> }
Command::Choices(oneshot::Sender<ResultUi<Choices>>)   // replaces Command::Servers
impl PhoneHub { pub(crate) fn choices(&self) -> Done<Choices>; }
```
`SipView.missing` keys: `phone.calls.setup.no_sub_account`, `no_default_number`, `no_server`, then the existing `no_password` and errors. `no_sip_user` now means the account lists no sub account.
The engine registers as `settings.sub_account`, with `own` = the default number. `replace_sip` stores the password under `settings.sub_account`. `apply_settings` deletes the previous sub account's SIP entry when the sub account changes. `remove_account` also deletes the chosen sub account's entry and clears both settings. Demo loads both demo choices without writing them.

- [ ] **Step 1: Failing tests** with the existing worker harness (`CallStarter`, `FakeSecrets`):
  - `calls_stay_off_until_each_choice_is_made`: the three keys in order, then the starter gets the chosen username and number, not the first routed one.
  - `a_vanished_default_number_turns_calls_off`: numbers without it → `no_default_number`.
  - `the_sip_password_is_stored_for_the_chosen_sub_account`.
  - `changing_the_sub_account_deletes_the_old_password`: fake secrets record `sip_entry(.., old)`, not the new one.
  - `removing_the_account_clears_the_choices`.
  - `a_failed_list_leaves_the_saved_choices`: `Choices` errors, settings unchanged.
- [ ] **Step 2:** `cargo test -p app --bin teams phone` fails.
- [ ] **Step 3:** Implement. `Choices` fetches the three lists in one task with `phone.settings.error.servers` / `KEYRING_ERROR` as today; demo returns fictional lists.
- [ ] **Step 4:** `cargo test -p app --bin teams phone` passes.
- [ ] **Step 5:** Commit `feat(phone): register as the chosen sub account and number`.

### Task 4: Ask, show and default

**Files:**
- Modify: `crates/app/src/phone/{settings_page.rs,setup_card.rs,panel.rs,new_message_dialog.rs}`, `crates/app-base/locales/*.yml`, `crates/app/src/layout_guard.rs`, `docs/decisions/0061-phone-rail-voipms-and-baresip.md`
- Create: `crates/app/src/phone/account_picker.rs`

**Interfaces — Consumes:** `PhoneHub::choices`, `Choices`, `account_choice::{missing, default_number, warnings}`.

The picker (three selects plus the warnings) is one view used by both the settings page and the setup card; it loads the lists when first shown and has a Retry on failure. The server matching the default number's `pop` is labelled "your number's server". The typed server field stays in settings.
The panel shows the setup card while `missing(..)` is some and the account is connected, until "Texts only for now" (in memory). New message preselects the default number only if it has SMS on, else nothing and Open disabled. The header uses the conversation's number, else the default number, else none.

- [ ] **Step 1: Failing tests:** `the_panel_asks_until_the_three_are_chosen`, `texts_only_closes_the_card_until_restart`, `new_message_preselects_only_the_default_number` (including an SMS-off default), `the_header_shows_no_number_without_a_choice`; add the picker to the existing `phone_messages_and_setup_fit_the_window` layout guard at both sizes.
- [ ] **Step 2:** they fail. **Step 3:** implement.
- [ ] **Step 4:** `cargo test -p app --bin teams phone`, `cargo test -p app layout_guard`, `cargo test -p app-base ui_locale` pass; `scripts/headless-shot.sh` screenshots of the card and the settings in `--demo`, looked at.
- [ ] **Step 5:** Commit `feat(phone): ask for the sub account, number and server`.

After the whole-branch review: merge into `combined`, build release, install to `~/.local/lib/rusty-teams-combined/teams`. The owner chooses his three and saves the SIP password himself; that is the first live check of the VoIP.ms field names.
