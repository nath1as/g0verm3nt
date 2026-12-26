<svelte:head>
	<title>Privacy &amp; ZDR architecture - xenosynthesis</title>
	<meta
		name="description"
		content="Structural Zero Data Retention (ZDR), strict anti-training isolation, public-only ReadStore provenance, and T5 cryptographic zero-overwrite deletion."
	/>
</svelte:head>

<h1>Privacy &amp; Zero Data Retention</h1>
<p class="lead">
	Privacy on xenosynthesis is enforced in the execution path — not as a policy promise, but as volatile memory
	handling, read-only provenance separation, network-disabled sandboxes, and cryptographic overwrite deletion.
</p>

<div class="notice">
	<strong>Per-request transparency:</strong> Every <code>POST /v1/chat/completions</code> response returns
	<code>X-Agd-Zdr</code> and <code>X-Agd-Training</code> headers attesting the active isolation policy on that request.
</div>

<h2>1. Structural ZDR on <code>/v1/chat/completions</code></h2>
<ul>
	<li>
		<strong><code>Zeroizing</code> volatile RAM-only proxy:</strong> Request prompts, repository snippets, and model
		completions on <code>POST /v1/chat/completions</code> are held exclusively in volatile RAM inside
		<code>Zeroizing</code> memory wrappers and scrubbed in place when dropped at request completion.
	</li>
	<li>
		<strong>Zero disk writes:</strong> The <code>/v1/chat/completions</code> proxy path performs zero disk writes for
		customer prompts, headers, or generated responses — no request logs, no swap-backed payload staging, and no retained
		transcripts.
	</li>
	<li>
		<strong>Header attestation:</strong> Every response asserts ZDR enforcement via <code>X-Agd-Zdr</code> alongside
		routing telemetry (<code>X-Agd-Route</code>, <code>X-Agd-Tokens-Saved</code>, <code>X-Agd-Zero-Token-Hit</code>).
	</li>
</ul>

<h2>2. Strict anti-training isolation</h2>
<ul>
	<li>
		<strong>Zero training on customer data:</strong> Customer prompts, source code, diffs, and repair contexts are never
		used for model pretraining, fine-tuning, RLHF, distillation, or evaluation corpus collection (asserted via
		<code>X-Agd-Training</code>).
	</li>
	<li>
		<strong>Cross-tenant isolation:</strong> Tenant workloads cannot observe or influence another tenant&rsquo;s context,
		billing records (<code>GET /v1/billing/:tenant_id</code>), or repair jobs (<code>/v1/jobs/repair</code>).
	</li>
	<li>
		<strong>Network-disabled repair sandboxes:</strong> Verification and repair jobs run inside
		<code>bwrap --unshare-net</code> (<code>bwrap_net_disabled</code>) so untrusted builds or tests cannot exfiltrate
		workspace state over the network, and emit a deterministic BLAKE3 <code>CegarReceipt</code>.
	</li>
</ul>

<h2>3. Public-only provenance of the shared <code>ReadStore</code> pool</h2>
<ul>
	<li>
		<strong>Strictly public sources:</strong> The shared <code>ReadStore</code> knowledge pool exposed via
		<code>GET /v1/shared/:slug/:key</code> is populated exclusively from public, open-source, or independently verified
		non-customer artifacts.
	</li>
	<li>
		<strong>Read-only at inference time:</strong> Inference and symbolic lookup paths mount <code>ReadStore</code>
		strictly read-only. Customer prompts, private repositories, and completions never write to or feed into the shared
		<code>ReadStore</code> pool.
	</li>
</ul>

<h2>4. Portable export &amp; <code>T5</code> cryptographic zero-overwrite deletion</h2>
<ul>
	<li>
		<strong>Pre-deletion export:</strong> Tenants can export their configuration and portable state at any time via
		<code>GET /v1/tenants/:id/export</code>.
	</li>
	<li>
		<strong><code>T5</code> cryptographic zero-overwrite deletion:</strong> Triggering
		<code>DELETE /v1/tenants/:id</code> (or deleting your account from the <a href="/dashboard">Dashboard</a>)
		immediately revokes every issued device refresh token, terminates active sessions, and executes a <code>T5</code>
		cryptographic zero-overwrite wipe across tenant keys, metadata, and hosted state so deleted data cannot be
		recovered.
	</li>
</ul>

<p class="row">
	<a class="btn" href="/docs">Read the API docs</a>
	<a class="btn secondary" href="/dashboard">Open dashboard</a>
</p>
