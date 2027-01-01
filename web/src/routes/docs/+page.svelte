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

	const previewSnippet = `curl -i ${baseUrl}/chat/completions \\
  -H "Authorization: Bearer $XENOSYNTHESIS_API_KEY" \\
  -H "Content-Type: application/json" \\
  -H "X-Agd-Concepts: preview" \\
  -H "X-Agd-Concept-Order: learned" \\
  -H "X-Agd-Concept-Batch: adaptive" \\
  -H "X-Agd-Zk-Cache: true" \\
  -H "X-Agd-Session-Key: $XENOSYNTHESIS_SESSION_KEY" \\
  -d '{
    "model": "Qwen4-35B-A3B",
    "messages": [{
      "role": "user",
      "content": "Are any of these tickets urgent?\\n- Checkout is down.\\n- Send a receipt."
    }]
  }'`;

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
		content="Quickstart snippets, privacy attestation headers, and OpenAI-compatible ZDR API reference for xenosynthesis."
	/>
</svelte:head>

<h1>Docs</h1>
<p class="lead">
	Drop-in OpenAI-compatible ZDR coding API (<code>POST /v1/chat/completions</code>), response attestation headers, and
	endpoint reference.
</p>

<div class="notice">
	<strong>Base URL:</strong> <code>{baseUrl}</code> &middot; <strong>Primary Model:</strong>
	<code>Qwen4-35B-A3B</code> &middot; <strong>ZDR:</strong> Volatile RAM-only request handling with zero disk writes on
	<code>/v1/chat/completions</code>.
</div>

<h2>Quickstart</h2>

<h3>1. <code>curl</code> (inspect privacy &amp; savings headers)</h3>
<pre><code>{curlSnippet}</code></pre>

<h3>2. Codex &amp; Aider</h3>
<pre><code>{sdkEnvSnippet}</code></pre>

<h3>3. Cursor, Cline, OpenCode &amp; Claude Code</h3>
<p>
	In your editor or CLI provider settings, enable an OpenAI-compatible custom endpoint and enter:
</p>
<pre><code>{cursorClineSnippet}</code></pre>
<p>
	Native protocol endpoints are also available on the same ZDR gateway:
	<code>POST /v1/messages</code> (Anthropic / Claude Code, preserving prompt-cache breakpoints) and
	<code>POST /v1/responses</code> (OpenAI Responses / Codex CLI, enforcing <code>store: false</code>).
	Pass <code>"model": "auto"</code> to opt in to automatic tiering; every response echoes the chosen model in
	<code>X-Agd-Model</code>.
</p>

<h3>4. <code>golem</code> (persistent coding workspace)</h3>
<p>
	<code>golem</code> pairs a local Rust terminal client (file reads and edits run on your machine) with a long-running
	hosted workspace authenticated via device code approval at <a href="/dashboard">Dashboard</a>.
</p>
<pre><code>{golemSnippet}</code></pre>

<h2 id="adaptive">Preview an independent record question</h2>
<p>
	Ask about up to 32 independent records in one user message. Use your gateway’s configured default model.
	Set <code>XENOSYNTHESIS_SESSION_KEY</code> to a private random secret of at least 16 bytes.
	Use a separate key for each data owner and interpretation of the question.
</p>
<pre><code>{previewSnippet}</code></pre>
<p>
	<code>preview</code> shows the planned <code>first_batch</code> without calling the classifier.
	A fresh session starts with the full set of necessary records. When prior results suggest a smaller batch,
	<code>adaptive</code> shows the proposed records, recent outcomes and upstream JSON sizes in bytes.
	<code>split</code> indicates whether the gateway would try the smaller batch first.
</p>
<p>
	Change <code>preview</code> to <code>only</code> to authorize up to two provider calls covering any listed
	records. The gateway checks the plan again and returns <code>Yes</code>, <code>No</code> or <code>Unknown</code>.
	This opt-in session reuses keyed observation digests and ordering statistics within a five-minute window.
	Check <code>usage</code> for reported tokens. Request bytes alone cannot establish billing savings.
</p>

<h2>Response headers</h2>
<p>
	Available headers depend on the chat route.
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
			<td>Confirms Zero Data Retention enforcement on the request path (volatile RAM only, zero disk writes).</td>
		</tr>
		<tr>
			<td><code>X-Agd-Training</code></td>
			<td>Confirms customer prompts, code, and completions are never used for training.</td>
		</tr>
		<tr>
			<td><code>X-Agd-Route</code></td>
			<td>Identifies the selected route. Independent record questions use <code>aessence-concepts</code>.</td>
		</tr>
		<tr>
			<td><code>X-Agd-Concepts-Calls</code></td>
			<td>Number of classifier calls made for this question. Previews and local answers use zero.</td>
		</tr>
		<tr>
			<td><code>X-Agd-Tokens-Saved</code></td>
			<td>Estimated number of upstream tokens saved compared to unoptimized forwarding.</td>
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
				Drop-in OpenAI-compatible ZDR coding endpoint with real-time streaming (SSE) and JSON responses, zero disk
				writes, and <code>X-Agd-*</code> attestation headers.
			</td>
		</tr>
		<tr>
			<td><code>POST /v1/jobs/repair</code></td>
			<td>
				Submits an automated repair job executed inside an isolated, network-disabled sandbox, returning a verified
				patch and cryptographic verification receipt.
			</td>
		</tr>
		<tr>
			<td><code>GET /v1/jobs/:id</code></td>
			<td>Retrieves status, verified patch output, and the cryptographic receipt for a repair job.</td>
		</tr>
		<tr>
			<td><code>POST /v1/webhooks/github</code></td>
			<td>CI Green-Keeper webhook receiver for automated PR verification and isolated repair dispatch.</td>
		</tr>
		<tr>
			<td><code>GET /v1/billing/:tenant_id</code></td>
			<td>Returns tenant usage, token-savings accounting, and billing state.</td>
		</tr>
		<tr>
			<td><code>GET /v1/tenants/:id/export</code></td>
			<td>Exports tenant configuration and portable account data prior to migration or deletion.</td>
		</tr>
		<tr>
			<td><code>DELETE /v1/tenants/:id</code></td>
			<td>Permanently wipes tenant keys, metadata, and hosted state using zero-overwrite deletion.</td>
		</tr>
	</tbody>
</table>

<p class="row">
	<a class="btn" href="/dashboard">Open dashboard</a>
	<a class="btn secondary" href="/privacy">Privacy &amp; ZDR guarantees</a>
</p>
