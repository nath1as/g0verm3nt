<script lang="ts">
	const baseUrl = 'https://api.xenosynthesis.com/v1';

	const curlSnippet = `curl -i ${baseUrl}/chat/completions \\
  -H "Authorization: Bearer $XENOSYNTHESIS_API_KEY" \\
  -H "Content-Type: application/json" \\
  -d '{
    "model": "Qwen4-35B-A3B",
    "messages": [
      { "role": "user", "content": "Fix the borrow-checker error in src/lib.rs" }
    ]
  }'`;

	const sdkEnvSnippet = `export OPENAI_BASE_URL="${baseUrl}"
export OPENAI_API_KEY="$XENOSYNTHESIS_API_KEY"

# Codex CLI
codex --model Qwen4-35B-A3B

# Aider
aider --openai-api-base "${baseUrl}" --openai-api-key "$XENOSYNTHESIS_API_KEY" --model openai/Qwen4-35B-A3B`;

	const pythonSdkSnippet = `from openai import OpenAI

client = OpenAI(
    base_url="${baseUrl}",
    api_key="YOUR_XENOSYNTHESIS_API_KEY",
)

resp = client.chat.completions.create(
    model="Qwen4-35B-A3B",
    messages=[{"role": "user", "content": "Explain ownership transfer in Rust."}],
)`;

	const cursorClineSnippet = `# Cursor / Cline / OpenCode / Claude Code (OpenAI-compatible provider)
Base URL: ${baseUrl}
API Key:  $XENOSYNTHESIS_API_KEY
Model ID: Qwen4-35B-A3B`;

	const golemSnippet = `# Build golem from source
cd golem
cargo build --release

# Authenticate device against your xenosynthesis account
golem login

# Inspect available models
curl -H "Authorization: Bearer $XENOSYNTHESIS_API_KEY" ${baseUrl}/models`;
</script>

<svelte:head>
	<title>Docs - xenosynthesis</title>
	<meta
		name="description"
		content="Quickstart snippets, transparency headers, and full OpenAI-compatible ZDR API reference for xenosynthesis."
	/>
</svelte:head>

<h1>Docs</h1>
<p class="lead">
	Drop-in OpenAI-compatible ZDR coding API (<code>POST /v1/chat/completions</code>), response transparency headers,
	and full endpoint reference.
</p>

<div class="notice">
	<strong>Base URL:</strong> <code>{baseUrl}</code> &middot; <strong>Primary Model:</strong>
	<code>Qwen4-35B-A3B</code> &middot; <strong>ZDR:</strong> Volatile RAM-only <code>Zeroizing</code> proxy (zero disk
	writes on <code>/v1/chat/completions</code>).
</div>

<h2>Quickstart</h2>

<h3>1. <code>curl</code> (inspect ZDR &amp; amplification headers)</h3>
<pre><code>{curlSnippet}</code></pre>

<h3>2. OpenAI SDK, Codex &amp; Aider</h3>
<pre><code>{sdkEnvSnippet}</code></pre>
<pre><code>{pythonSdkSnippet}</code></pre>

<h3>3. Cursor, Cline, OpenCode &amp; Claude Code</h3>
<p>
	In your editor or CLI provider settings, enable an OpenAI-compatible custom endpoint and enter:
</p>
<pre><code>{cursorClineSnippet}</code></pre>

<h3>4. <code>golem</code> (Mind/Hands persistent memory)</h3>
<p>
	<code>golem</code> pairs a local Rust terminal client (file reads and edits run on your machine) with a long-running
	hosted mind daemon authenticated via device code approval at <a href="/dashboard">Dashboard</a>.
</p>
<pre><code>{golemSnippet}</code></pre>

<h2>Response transparency headers</h2>
<p>
	Every <code>POST /v1/chat/completions</code> response includes explicit headers reporting privacy isolation and
	Aessence Symbolic + CEGAR routing:
</p>
<table>
	<thead>
		<tr>
			<th scope="col">Header</th>
			<th scope="col">Description</th>
		</tr>
	</thead>
	<tbody>
		<tr>
			<td><code>X-Agd-Zdr</code></td>
			<td>
				Confirms structural Zero Data Retention on the request path (<code>Zeroizing</code> volatile RAM-only proxy,
				zero disk writes).
			</td>
		</tr>
		<tr>
			<td><code>X-Agd-Training</code></td>
			<td>
				Confirms strict anti-training isolation: customer prompts, code, and completions are never used for training.
			</td>
		</tr>
		<tr>
			<td><code>X-Agd-Route</code></td>
			<td>
				Identifies the execution route selected (e.g., symbolic zero-token resolution, Code-JEPA/CEGAR amplified
				route, or upstream inference).
			</td>
		</tr>
		<tr>
			<td><code>X-Agd-Tokens-Saved</code></td>
			<td>
				Number of model tokens saved by Aessence symbolic resolution and CEGAR amplification compared to raw
				inference.
			</td>
		</tr>
		<tr>
			<td><code>X-Agd-Zero-Token-Hit</code></td>
			<td>
				Indicates whether the query was resolved deterministically in <code>0</code> model tokens (<code>15/15</code>
				symbolic tasks in <code>0</code> tokens on the 18-task Rust bench).
			</td>
		</tr>
	</tbody>
</table>

<h2>API endpoint reference</h2>
<table>
	<thead>
		<tr>
			<th scope="col">Endpoint</th>
			<th scope="col">Purpose &amp; Guarantees</th>
		</tr>
	</thead>
	<tbody>
		<tr>
			<td><code>GET /v1/models</code></td>
			<td>OpenAI-compatible model catalog (including <code>Qwen4-35B-A3B</code>).</td>
		</tr>
		<tr>
			<td><code>POST /v1/chat/completions</code></td>
			<td>
				Drop-in OpenAI-compatible ZDR coding completion endpoint with Aessence Symbolic + CEGAR amplification, Code-JEPA
				surprise routing, zero disk writes, and <code>X-Agd-*</code> transparency headers.
			</td>
		</tr>
		<tr>
			<td><code>POST /v1/jobs/repair</code></td>
			<td>
				Submits a sandboxed CEGAR repair job executed inside <code>bwrap --unshare-net</code>
				(<code>bwrap_net_disabled</code>), producing a verifiable BLAKE3 <code>CegarReceipt</code>.
			</td>
		</tr>
		<tr>
			<td><code>GET /v1/jobs/:id</code></td>
			<td>Retrieves status, verified patch output, and the BLAKE3 <code>CegarReceipt</code> for a repair job.</td>
		</tr>
		<tr>
			<td><code>POST /v1/webhooks/github</code></td>
			<td>CI Green-Keeper webhook receiver for automated PR verification and sandboxed repair dispatch.</td>
		</tr>
		<tr>
			<td><code>GET /v1/billing/:tenant_id</code></td>
			<td>Returns tenant usage, token-savings accounting, and billing state.</td>
		</tr>
		<tr>
			<td><code>GET /v1/shared/:slug/:key</code></td>
			<td>
				Read-only lookup against the shared <code>ReadStore</code> pool. Strictly public-only provenance; isolated
				from private tenant traffic.
			</td>
		</tr>
		<tr>
			<td><code>GET /v1/tenants/:id/export</code></td>
			<td>Exports tenant configuration and portable state prior to migration or deletion.</td>
		</tr>
		<tr>
			<td><code>DELETE /v1/tenants/:id</code></td>
			<td>
				Executes <code>T5</code> cryptographic zero-overwrite deletion across tenant keys, state, and hosted slot data.
			</td>
		</tr>
	</tbody>
</table>

<p class="row">
	<a class="btn" href="/dashboard">Open dashboard</a>
	<a class="btn secondary" href="/privacy">Privacy &amp; ZDR guarantees</a>
</p>
