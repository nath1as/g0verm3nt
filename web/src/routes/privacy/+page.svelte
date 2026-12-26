<svelte:head>
	<title>Privacy &amp; ZDR - xenosynthesis</title>
	<meta
		name="description"
		content="Structural Zero Data Retention (ZDR), strict anti-training isolation, network-disabled verification sandboxes, and permanent zero-overwrite deletion."
	/>
</svelte:head>

<h1>Privacy &amp; Zero Data Retention</h1>
<p class="lead">
	Privacy on xenosynthesis is enforced directly in the request pipeline — volatile RAM-only processing, strict tenant
	separation, network-disabled sandboxes, and permanent zero-overwrite erasure.
</p>

<div class="notice">
	<strong>Per-request attestation:</strong> Every <code>POST /v1/chat/completions</code> response returns
	<code>X-Agd-Zdr</code> and <code>X-Agd-Training</code> headers confirming the isolation policy applied to that
	request.
</div>

<h2>1. Structural ZDR on <code>/v1/chat/completions</code></h2>
<ul>
	<li>
		<strong>Volatile RAM-only handling:</strong> Request prompts, repository snippets, and completions on
		<code>POST /v1/chat/completions</code> live exclusively in volatile memory and are wiped immediately when the request
		finishes.
	</li>
	<li>
		<strong>Zero disk writes:</strong> The <code>/v1/chat/completions</code> proxy path writes zero bytes of customer
		prompts, headers, or generated responses to disk — no request logs, no payload staging, and no retained transcripts.
	</li>
	<li>
		<strong>Header attestation:</strong> Every response reports active ZDR enforcement via <code>X-Agd-Zdr</code>
		alongside opaque routing tier (<code>X-Agd-Route</code>) and token savings (<code>X-Agd-Tokens-Saved</code>).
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
		<strong>Network-disabled verification sandboxes:</strong> Automated repair and verification jobs execute inside
		isolated, network-disabled sandboxes so untrusted builds or tests cannot send workspace data over the network, and
		return a cryptographic verification receipt.
	</li>
</ul>

<h2>3. Portable export &amp; permanent zero-overwrite deletion</h2>
<ul>
	<li>
		<strong>Pre-deletion export:</strong> Tenants can export their configuration and portable account data at any time
		via <code>GET /v1/tenants/:id/export</code>.
	</li>
	<li>
		<strong>Permanent erasure:</strong> Calling <code>DELETE /v1/tenants/:id</code> (or deleting your account from the
		<a href="/dashboard">Dashboard</a>) immediately revokes every issued token, terminates active sessions, and performs a
		zero-overwrite wipe across tenant keys, metadata, and hosted state so deleted data cannot be recovered.
	</li>
</ul>

<p class="row">
	<a class="btn" href="/docs">Read the API docs</a>
	<a class="btn secondary" href="/dashboard">Open dashboard</a>
</p>
