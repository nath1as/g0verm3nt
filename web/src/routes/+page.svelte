<svelte:head>
	<title>xenosynthesis — Drop-In ZDR Coding API</title>
	<meta
		name="description"
		content="Drop-in OpenAI-compatible Zero Data Retention coding API (POST /v1/chat/completions) with Aessence Symbolic + CEGAR amplification, Code-JEPA routing, golem persistent memory, and CI Green-Keeper."
	/>
</svelte:head>

<h1>Drop-in ZDR coding API.</h1>
<p class="lead">
	OpenAI-compatible <code>POST /v1/chat/completions</code> for Cursor, Claude Code, Codex, Cline, Aider, OpenCode, and
	<code>golem</code> — structurally Zero Data Retention, zero training on customer data, and amplified by Aessence
	Symbolic + CEGAR verification.
</p>

<p class="row">
	<a class="btn" href="/docs">API quickstart</a>
	<a class="btn secondary" href="/signin">Sign in or create an account</a>
</p>

<div class="notice">
	<strong>Structural privacy, verified on every response.</strong>
	<code>/v1/chat/completions</code> runs through a <code>Zeroizing</code> volatile RAM-only proxy with zero disk writes
	and strict anti-training isolation. Inspect every response via
	<code>X-Agd-Zdr</code>, <code>X-Agd-Training</code>, <code>X-Agd-Route</code>, <code>X-Agd-Tokens-Saved</code>, and
	<code>X-Agd-Zero-Token-Hit</code>.
</div>

<h2>Verified benchmarks</h2>
<table>
	<thead>
		<tr>
			<th scope="col">Suite / System</th>
			<th scope="col">Measured Result</th>
			<th scope="col">Baseline / Mechanism</th>
		</tr>
	</thead>
	<tbody>
		<tr>
			<td><code>Qwen4-35B-A3B</code> 18-task live Rust bench</td>
			<td><strong>18/18 (100%)</strong> pass rate</td>
			<td>vs. raw <strong>10/18 (55.6%)</strong></td>
		</tr>
		<tr>
			<td>Token efficiency (18-task Rust bench)</td>
			<td><strong>27.0% token savings</strong> (3,922 vs. 5,370)</td>
			<td><strong>15/15</strong> symbolic tasks in <strong>0</strong> tokens</td>
		</tr>
		<tr>
			<td>End-to-end latency (18-task Rust bench)</td>
			<td><strong>3.27x speedup</strong> (142.7 s vs. 466.2 s)</td>
			<td>Aessence Symbolic + CEGAR amplification</td>
		</tr>
		<tr>
			<td>Sandboxed CEGAR repair (4-tenant &times; 3-job burst)</td>
			<td><strong>12/12</strong> passed (<code>p50 = 941 ms</code>, <code>p95 = 1,030 ms</code>)</td>
			<td><code>bwrap --unshare-net</code> (<code>bwrap_net_disabled</code>) + BLAKE3 <code>CegarReceipt</code></td>
		</tr>
		<tr>
			<td>Live mixed Rust/TS/Python ZDR bench (9 tasks)</td>
			<td><strong>9/9</strong> (100%) vs. raw <strong>8/9</strong> (88.9%)</td>
			<td><strong>69.1%</strong> token savings (324 vs. 1,048), <strong>2.02x</strong> speedup, <code>canary_on_disk=false</code></td>
		</tr>
		<tr>
			<td>Code-JEPA surprise routing</td>
			<td><strong>282.02x</strong> Violation-of-Expectation surprise separation</td>
			<td>VICReg anti-collapse</td>
		</tr>
	</tbody>
</table>

<h2>Primary wedge: OpenAI-compatible ZDR coding API</h2>
<p>
	Point your existing harness at <code>POST /v1/chat/completions</code> with no SDK lock-in:
</p>
<ul>
	<li>
		<strong>Drop-in harness compatibility:</strong> Works directly with Cursor, Claude Code, Codex, Cline, Aider, OpenCode,
		and <code>golem</code>.
	</li>
	<li>
		<strong>Zero-token symbolic resolution:</strong> Deterministic symbolic queries resolve in <code>0</code> model
		tokens and report <code>X-Agd-Zero-Token-Hit</code> and <code>X-Agd-Tokens-Saved</code>.
	</li>
	<li>
		<strong>Structural ZDR &amp; zero training:</strong> Volatile RAM-only <code>Zeroizing</code> proxy with zero disk
		writes; customer prompts and code are never used for training. See <a href="/privacy">Privacy &amp; ZDR</a>.
	</li>
</ul>

<h2>Expansion wedges</h2>
<section class="card" aria-labelledby="wedge-golem">
	<h3 id="wedge-golem"><code>golem</code> — Mind/Hands persistent memory</h3>
	<p>
		A Rust terminal client (the hands) paired with a long-running mind daemon that keeps working history across sessions.
		Local file reads and edits execute on your machine while device-approved short-lived EdDSA tokens authenticate your
		hosted mind.
	</p>
</section>

<section class="card" aria-labelledby="wedge-ci">
	<h3 id="wedge-ci">CI Green-Keeper — verified PR webhook</h3>
	<p>
		Automated pull-request repair via <code>POST /v1/webhooks/github</code> and <code>POST /v1/jobs/repair</code>. Every
		candidate patch is verified inside a network-disabled <code>bwrap --unshare-net</code> sandbox and attested with a
		BLAKE3 <code>CegarReceipt</code>.
	</p>
</section>

<p class="row">
	<a class="btn" href="/docs">Read the API docs</a>
	<a class="btn secondary" href="/dashboard">Open dashboard</a>
</p>
