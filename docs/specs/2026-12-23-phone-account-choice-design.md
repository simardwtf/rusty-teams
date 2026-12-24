# Phone: choose the sub account, default number and server

Status: draft for approval, 2026-12-23. Target: the owner's fork. Branch `phone-account-choice`, from `combined`.

## 1. Intent

A VoIP.ms account that is connected through the API can have several numbers and sub accounts. Today Rusty Teams picks for the user: calls register as the SIP user the first routed number points to, and new texts default to the first number with SMS on. It never asks which sub account to use on this computer. The user should choose; all numbers stay available and the choice is the default.

## 2. Goals, non-goals, anti-goals

Goals:
1. Pick the sub account, the default number and the SIP server from lists read from VoIP.ms, in Settings → Phone and on the Phone setup card right after connecting.
2. Every number stays visible and usable for texts. The chosen number is only the default.
3. Say plainly why calls are off, or why incoming calls will not arrive.

Non-goals: creating or editing sub accounts, routing or caller ID through the API; hiding numbers; more than one registration at a time; filling the SIP password from the API.

Anti-goals: the app picking any of the three by itself; a sub account password from the API reaching a struct, log, database or keyring.

## 3. Behaviour

Nothing is preselected on a new or upgraded install.

**Asked right after connecting** (my call): while any of the three is missing, the Phone panel shows the setup card with the three lists. A "Texts only for now" button closes it until the app restarts, and texting works without the choices.

**Calls start from the saved values** (my call). The app does not ask VoIP.ms at startup whether the sub account still exists; a deleted one fails to register and says why. The lists and the warnings below appear in the settings and on the setup card. A default number that the last sync no longer lists counts as not chosen; a sub account does so when a loaded list lacks it.

Only sub accounts are offered, not the main account's own SIP user. With no sub account at all, the card says to create one in the VoIP.ms portal.

**Sub account** (stored setting `sub_account`, the SIP user). Calls register as this user and no other. Its password is the one typed into the existing SIP password field, kept in the keyring as today. Changing the sub account deletes the previous one's password from the keyring (my call: one stored SIP password per computer).

**Default number** (`default_number`, E.164). It is:
- preselected as "From" in New message, if it has SMS on; otherwise nothing is preselected and Open stays disabled until a number is picked;
- shown in the Phone header when no conversation is selected;
- recorded as the own number of calls.
Without a choice, nothing is preselected and the header shows no number. Existing conversations keep their own number.

**Server** (`sip_server`, already exists). Chosen from the VoIP.ms server list. The server that matches the default number's Point of Presence is labelled "your number's server"; it is not selected automatically. The typed server field stays, for when the list cannot be loaded (my call).

**Why calls are off**, first that applies: no account; no sub account chosen; no default number chosen; no server chosen; no SIP password; then the existing errors. 
**Warnings** (calls still register):
- the default number is routed directly to a **different** SIP account: "Incoming calls to this number will not ring here". Ring groups, menus, queues and forwarding are not judged: no warning;
- the server is not on the default number's Point of Presence: the same consequence, naming the number's server;
- the chosen sub account has Encrypted SIP Traffic off: registration will fail until it is turned on in the VoIP.ms portal.

Changing the sub account, number or server restarts the call engine. Remove account also clears `sub_account` and `default_number` and deletes the chosen sub account's password.

Demo mode has a demo sub account and number already chosen, so demo screenshots and calls keep working.

## 4. Data

Read-only API calls with the existing API password:
- `getSubAccounts`: `accounts[].account` (the SIP user), `description`, `sip_traffic` (Encrypted SIP Traffic). The response also contains `password`; the client must not deserialize it. Status `no_subaccount` is an empty list.
- `getDIDsInfo`: adds `pop` to what is already read (`did`, `routing`, `sms_enabled`).
- `getServersInfo`: already read; `server_pop` matches a number's `pop`.

Field names come from the `ecliptical/voip-ms` client, which was checked against live responses; VoIP.ms's own documentation is behind a browser challenge. The parser tolerates missing fields. The first opening of the settings with a real account is the live check.

No database migration: the two new values are rows in the existing `phone_settings` table. The lists are fetched when the settings or the setup card open and are not stored.

## 5. Constraints

- Rust, GPUI, the existing `phone-voipms`, `app-state` and `app` crates; no new dependency.
- TLS with mandatory SRTP, as today.
- Texts in English and German; other complete locales get the English text.
- No real account data in tests, logs or screenshots.

## 6. Approaches

1. **Choose sub account, number and server (picked).** Three lists, nothing automatic.
2. Route-following: ask only for the number and use whatever sub account it is routed to. Fewer clicks, but the user cannot pick the sub account, which is the point of this change.
3. A second field for typing the SIP user. No API call, but typos, and the server and encryption checks are lost.

## 7. Limits

A call that reaches the chosen sub account through another number is still recorded under the default number, as calls are today under the first number.

## 8. Left to the builder

Widget layout inside the existing Phone settings, type names, how the lists are cached while the dialog is open, the wording of texts.
