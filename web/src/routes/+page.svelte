<svelte:head>
	<title>xenosynthesis — Drop-In ZDR Coding API</title>
	<meta
		name="description"
		content="Drop-in OpenAI-compatible Zero Data Retention coding API (POST /v1/chat/completions) for any editor or CLI harness — zero training on customer data, lower token spend, and verified patch automation."
	/>
</svelte:head>

<h1>Drop-in ZDR coding API.</h1>
<p class="lead">
	OpenAI-compatible <code>POST /v1/chat/completions</code> for Cursor, Claude Code, Codex, Cline, Aider, OpenCode, and
	<code>golem</code> — structurally Zero Data Retention, zero training on customer data, and built for higher pass rates
	with fewer tokens.
</p>

<p class="row">
	<a class="btn" href="/docs">API quickstart</a>
	<a class="btn secondary" href="/signin">Sign in or create an account</a>
</p>

<div class="notice">
	<strong>Structural privacy, verified on every response.</strong>
	<code>/v1/chat/completions</code> runs strictly in volatile RAM with zero disk writes and hard anti-training
	isolation. Inspect every response via <code>X-Agd-Zdr</code>, <code>X-Agd-Training</code>,
	<code>X-Agd-Route</code>, and <code>X-Agd-Tokens-Saved</code>.
</div>

<h2>Measured results</h2>
<table>
	<thead>
		<tr>
			<th scope="col">Benchmark</th>
			<th scope="col">Result</th>
			<th scope="col">Notes</th>
		</tr>
	</thead>
	<tbody>
		<tr>
			<td>18-task live Rust suite (<code>Qwen4-35B-A3B</code>)</td>
			<td><strong>18/18 (100%)</strong> pass rate</td>
			<td>vs. baseline <strong>10/18 (55.6%)</strong></td>
		</tr>
		<tr>
			<td>Token efficiency (18-task Rust suite)</td>
			<td><strong>27.0% token savings</strong> (3,922 vs. 5,370)</td>
			<td><strong>15/15</strong> routine tasks solved at <strong>0</strong> upstream tokens</td>
		</tr>
		<tr>
			<td>End-to-end latency (18-task Rust suite)</td>
			<td><strong>3.27x speedup</strong> (142.7 s vs. 466.2 s)</td>
			<td>Server-side acceleration &amp; verification</td>
		</tr>
		<tr>
			<td>Mixed Rust/TS/Python live suite (9 tasks)</td>
			<td><strong>9/9 (100%)</strong> vs. baseline <strong>8/9 (88.9%)</strong></td>
			<td><strong>69.1%</strong> completion token savings (324 vs. 1,048), <strong>2.02x</strong> speedup</td>
		</tr>
		<tr>
			<td>Isolated repair burst (4 tenants &times; 3 jobs)</td>
			<td><strong>12/12</strong> passed (<code>p50 = 941 ms</code>, <code>p95 = 1,030 ms</code>)</td>
			<td>Network-disabled sandbox + cryptographic verification receipt</td>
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
		<strong>Lower token spend &amp; faster responses:</strong> Transparent optimization trims wasted tokens and reports
		savings via <code>X-Agd-Tokens-Saved</code>.
	</li>
	<li>
		<strong>Structural ZDR &amp; zero training:</strong> Volatile RAM-only request handling with zero disk writes;
		customer prompts and code are never used for training. See <a href="/privacy">Privacy &amp; ZDR</a>.
	</li>
</ul>

<h2>Expansion wedges</h2>
<section class="card" aria-labelledby="wedge-golem">
	<h3 id="wedge-golem"><code>golem</code> — persistent coding workspace</h3>
	<p>
		A Rust terminal client (your local hands) paired with a long-running hosted backend that keeps working history across
		sessions. File reads and edits run on your machine while short-lived device-approved tokens authenticate your account.
	</p>
</section>

<section class="card" aria-labelledby="wedge-ci">
	<h3 id="wedge-ci">CI Green-Keeper — verified PR automation</h3>
	<p>
		Automated pull-request repair via <code>POST /v1/webhooks/github</code> and <code>POST /v1/jobs/repair</code>. Every
		candidate patch is verified inside an isolated, network-disabled sandbox and attested with a cryptographic receipt.
	</p>
</section>

<p class="row">
	<a class="btn" href="/docs">Read the API docs</a>
	<a class="btn secondary" href="/dashboard">Open dashboard</a>
</p>
