# Provider keys at runtime, and the vault (plan chunks P1 and P4)

*Spec for implementation. Read `docs/GOLEM-HOSTED-PLAN.md` section 9 and `docs/specs/PROTOCOL-V1.md` first.*

## 1. Goal

Today a provider API key reaches the daemon only through `config.toml` or an environment variable read at start. A hosted tenant has neither. The user must be able to enter a key **in golem**, have the daemon start using it without a restart, and have it stored so that it never appears in the mind's memory, in events, in status output or in logs.

Naming: the account at xenosynthesis.com is handled by `golem login` (already built). Model-provider keys are handled by the `/provider` commands below. `/login <provider>` is kept as an alias because users of other tools will type it.

## 2. Protocol (`agd-proto`)

- New type `Secret(String)`: serialises as a plain string; its `Debug` and `Display` print `<redacted>`; no `PartialEq` on its content in logs or panics (derive `PartialEq` for tests only through a constant-time comparison helper or compare via an explicit accessor).
- Requests:
  - `ProviderList` → `Response::ProviderList { providers: Vec<ProviderStatus> }`
  - `ProviderSetCredential { provider: String, secret: Secret }` → `Ack` or `Error`
  - `ProviderClear { provider: String }` → `Ack`
- `ProviderStatus { id: String, configured: bool, source: Option<String> /* "vault" | "config" | "env" */, default_model: Option<String> }`. Never contains any part of a key.
- Capability string `providers` in `Welcome`.
- Golden fixtures for each new shape (with an obviously fake key).

Provider ids: `anthropic`, `openai`, `gemini`, `synthetic`.

## 3. Daemon

### 3.1 Precedence
Vault, then `api_key` in `config.toml`, then the environment variable. `ProviderClear` removes the vault entry only; the provider may remain configured from the other sources and `ProviderList` says which.

### 3.2 Setting a key
1. Trim it; reject empty, shorter than 8 characters, or containing whitespace or control characters.
2. **Register it with the secret redactor before anything else**, so it can never be written out even if a later step fails.
3. Validate it with one request to the provider. Prefer the provider's model-listing endpoint if the HTTP transport can do a plain GET cleanly; otherwise a generation with a one-token limit on that provider's cheapest known model. A definite authentication failure rejects the key (`Error{code:"invalid_credential"}`) and stores nothing. A network failure or timeout stores nothing and returns `Error{code:"provider_unreachable"}`; do not store unvalidated keys.
4. Store it in the vault.
5. Rebuild that provider's endpoint and aliases in the router, including the `default` alias if the configured default model belongs to that provider.
6. If the active model had fallen back because the default could not be resolved, switch to the configured default and emit `ModelChanged`. Emit `StatusChanged`.

### 3.3 Swapping the router safely
The router is shared as `Arc<ModelRouter>` and built once. Make the swap atomic and cheap: either give `ModelRouter` interior mutability for its endpoint and alias tables, or hold it behind one shared handle that is replaced. Requirements:
- A turn in flight finishes with the router it started with. The new key applies from the next LLM call or the next turn, whichever the chosen mechanism gives; state which in the report.
- The cost ledger is preserved across a swap.
- The redactor used by the engine sees the new secret immediately (it is built once today from `collect_known_secrets`; it needs the same treatment).

### 3.4 Vault
- `trait Vault { load_all, put(provider, secret), remove(provider) }`, with `FileVault` storing one file `vault.json` in the daemon's state directory (beside, not inside, the aeXistence store), mode `0600`, written atomically.
- **Encryption.** If `AGD_VAULT_KEY` is set (32 random bytes, base64), entries are encrypted with an authenticated cipher (XChaCha20-Poly1305 or AES-256-GCM from a maintained pure-Rust crate), a fresh random nonce per write, provider id as associated data. A wrong key or tampered file is an error at start, not silent data loss.
- If `AGD_VAULT_KEY` is not set: in `effector = "local"` mode the vault stores keys unencrypted in the `0600` file (equivalent to `api_key` in `config.toml`) and the daemon prints one startup warning saying so; in `effector = "client"` mode `ProviderSetCredential` is refused with `Error{code:"vault_unavailable"}`.
- Secrets never go into the aeXistence store, the JSONL mirror, receipts, events, `Status` or any log line. Errors about a key name the provider, never the key.
- Zero the plaintext buffers you control after use where practical (best effort; say what was done).

Open for hosting (not in this chunk): on scale-to-zero hosting the local disk is lost at sleep, so the vault needs a persistent home (an encrypted object beside the tenant's store, key held by the platform). The `Vault` trait is the seam.

## 4. Golem

- `/provider` lists providers with their state and source.
- `/provider add <name>` (alias `/login <name>`) switches the input line into **secret entry**: the prompt reads `API key for <name>:`, typed and pasted characters are shown as `•`, Enter submits, Esc cancels. The key is never placed in the transcript, the input history, the hint line, a debug dump or an error message, and it is cleared from the input buffer on submit and cancel. A key must not be accepted as a command argument (it would be shown on screen); `/provider add synthetic sk-…` is refused with an explanation and the argument is not echoed back.
- `/provider remove <name>` (alias `/logout <name>`).
- Results are shown as one line: `synthetic: key accepted, using synthetic:syn:small:text` or the error.
- All three commands require the `providers` capability.
- For scripts: `golem provider set <name>` reads the key from standard input (refuses a terminal on stdin unless `--prompt` is given, in which case it reads without echo), connects, sends it, prints the result. `golem provider list` and `golem provider remove <name>` likewise.

## 5. Tests and acceptance

- Daemon started with no keys; `ProviderSetCredential` for `synthetic` against a mock transport; the next turn succeeds with no restart, and the active model is the configured Synthetic default.
- **Leak test.** After a set and a full turn in which the model's tool output contains the key text: the key string appears nowhere in the store directory, the JSONL mirror, the event ring, any `Status` or snapshot response, the daemon's captured stderr, or `Debug` output of the request; with `AGD_VAULT_KEY` set it does not appear in `vault.json` either.
- Invalid key (mock returns 401): rejected, nothing stored, previous state intact. Unreachable provider: nothing stored.
- Restart with the same state directory: the key is loaded from the vault; with a wrong `AGD_VAULT_KEY` the daemon refuses to start with a clear error.
- `ProviderClear` falls back to config or environment when present and `ProviderList` reports the source correctly in each case.
- Client mode without `AGD_VAULT_KEY`: set is refused.
- A turn in flight during a set completes; the cost ledger total before and after the swap is continuous.
- Golem: secret entry never renders the key (assert on rendered frames), never stores it in history, clears the buffer; the argument form is refused without echo; the three commands are hidden without the capability.
- `tools/smoke/run.sh` gains a scenario: daemon started with no key, key entered through the golem pty driver, then a turn succeeds; the script greps the temp directory and all captured output for the key.
- Both workspaces build without warnings; all tests pass; existing golden files unchanged; `golem/tools/check_golem_deps.sh` passes.

## 6. Notes for the implementer

- New crates may be fetched for the cipher and base64.
- Where this spec and the code disagree on a detail, stop and report rather than inventing.
- Do not add subscription sign-in (chunk P3) here.
