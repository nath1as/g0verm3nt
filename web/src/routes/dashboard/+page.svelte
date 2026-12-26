<script lang="ts">
	let { data, form } = $props();
	const day = (s: number | null) => (s ? new Date(s * 1000).toISOString().slice(0, 10) : 'never');

	const baseUrl = 'https://api.xenosynthesis.com/v1';
	const modelId = 'Qwen4-35B-A3B';
	const curlSnippet = `curl -i ${baseUrl}/chat/completions \\
  -H "Authorization: Bearer $XENOSYNTHESIS_API_KEY" \\
  -H "Content-Type: application/json" \\
  -d '{"model":"${modelId}","messages":[{"role":"user","content":"Fix the failing test"}]}'`;

	let copied = $state(false);
	let copyError = $state(false);

	async function copyCurl() {
		copyError = false;
		try {
			await navigator.clipboard.writeText(curlSnippet);
			copied = true;
			setTimeout(() => {
				copied = false;
			}, 2000);
		} catch {
			copyError = true;
		}
	}
</script>

<svelte:head>
	<title>Dashboard - xenosynthesis</title>
	<meta name="robots" content="noindex" />
</svelte:head>

<h1>Dashboard</h1>

<section class="card" aria-labelledby="acct">
	<h2 id="acct">Account</h2>
	<p>Signed in as <strong>{data.user.email}</strong>.</p>
	<div class="row">
		{#if data.user.isAdmin}<a class="btn secondary" href="/admin">Admin</a>{/if}
		<form method="POST" action="?/signout"><button type="submit" class="secondary">Sign out</button></form>
	</div>
</section>

<section class="card" aria-labelledby="zdr-api">
	<h2 id="zdr-api">Drop-In ZDR API</h2>
	<p class="badges">
		<span class="tag">Zero Data Retention</span>
		<span class="tag">Zero Training</span>
		<span class="tag">OpenAI-Compatible</span>
	</p>
	<p class="muted">
		Point Cursor, Claude Code, Codex, Cline, Aider, OpenCode, or <code>golem</code> at <code>POST /v1/chat/completions</code>.
		Requests traverse a volatile RAM-only <code>Zeroizing</code> proxy with zero disk writes and inspectable
		<code>X-Agd-Zdr</code> and <code>X-Agd-Training</code> headers.
	</p>
	<table>
		<tbody>
			<tr>
				<th scope="row">Base URL</th>
				<td><code>{baseUrl}</code></td>
			</tr>
			<tr>
				<th scope="row">Model ID</th>
				<td><code>{modelId}</code> <span class="muted">(discoverable via <code>GET /v1/models</code>)</span></td>
			</tr>
			<tr>
				<th scope="row">Headers</th>
				<td>
					<code>X-Agd-Zdr</code>, <code>X-Agd-Training</code>, <code>X-Agd-Route</code>,
					<code>X-Agd-Tokens-Saved</code>, <code>X-Agd-Zero-Token-Hit</code>
				</td>
			</tr>
		</tbody>
	</table>
	<pre><code>{curlSnippet}</code></pre>
	{#if copyError}
		<div class="notice error" role="alert">Clipboard access was unavailable. Select and copy the snippet above.</div>
	{/if}
	<div class="row">
		<button type="button" onclick={copyCurl}>{copied ? 'Copied' : 'Copy curl snippet'}</button>
		<a class="btn secondary" href="/docs">API docs &amp; harness quickstarts</a>
		<a class="btn secondary" href="/privacy">Privacy &amp; ZDR guarantees</a>
	</div>
</section>

<section class="card" aria-labelledby="tenant">
	<h2 id="tenant">Hosted mind</h2>
	{#if !data.tenant}
		<p>You do not have a hosted slot. Hosting is not live yet. If you have an invitation code, enter it to reserve one.</p>
		{#if form?.redeem}<div class="notice error" role="alert">{form.redeem}</div>{/if}
		<form method="POST" action="?/redeem">
			<label for="code">Invitation code</label>
			<input id="code" name="code" autocomplete="off" autocapitalize="characters" spellcheck="false" placeholder="XXXX-XXXX-XXXX-XXXX" required />
			<p><button type="submit">Redeem</button></p>
		</form>
	{:else if data.tenant.status === 'suspended'}
		<div class="notice error">Your hosted slot is suspended.</div>
	{:else if !data.tenant.hasEndpoint}
		{#if form?.redeemed}<div class="notice ok" role="status">Invitation accepted.</div>{/if}
		<div class="notice">
			<strong>Hosting is not live yet.</strong> Your slot is reserved (active, from an invitation, created {day(data.tenant.created_at)}),
			but there is no address to connect to until hosting exists.
		</div>
	{:else}
		<p>Your hosted mind is active.</p>
	{/if}
</section>

<section class="card" aria-labelledby="devs">
	<h2 id="devs">Devices</h2>
	{#if form?.revoke}<div class="notice error" role="alert">{form.revoke}</div>{/if}
	{#if form?.revoked}<div class="notice ok" role="status">Device revoked.</div>{/if}
	{#if data.devices.length === 0}
		<p class="muted">No devices. golem appears here after you approve it from <code>golem login</code>.</p>
	{:else}
		<table>
			<thead><tr><th scope="col">Name</th><th scope="col">Added</th><th scope="col">Last used</th><th scope="col"><span class="skip-text">Action</span></th></tr></thead>
			<tbody>
				{#each data.devices as d (d.id)}
					<tr>
						<td>{d.name}</td>
						<td>{day(d.created_at)}</td>
						<td>{day(d.last_used_at)}</td>
						<td>
							<form method="POST" action="?/revoke">
								<input type="hidden" name="device_id" value={d.id} />
								<button type="submit" class="danger" aria-label="Revoke {d.name}">Revoke</button>
							</form>
						</td>
					</tr>
				{/each}
			</tbody>
		</table>
	{/if}
</section>

<section class="card" aria-labelledby="del">
	<h2 id="del">Delete account</h2>
	<p>
		This deletes your account, signs out and revokes every device, and executes <code>T5</code> cryptographic
		zero-overwrite deletion across tenant keys and state. It cannot be undone.
	</p>
	{#if form?.delete}<div class="notice error" role="alert">{form.delete}</div>{/if}
	<form method="POST" action="?/delete">
		<label for="confirm">Type your email address to confirm</label>
		<input id="confirm" name="confirm" type="email" autocomplete="off" required />
		<p><button type="submit" class="danger">Delete my account</button></p>
	</form>
</section>

<style>
	.skip-text { position: absolute; left: -999px; }
	.badges { display: flex; gap: 0.4rem; flex-wrap: wrap; margin: 0.5rem 0 0.75rem; }
	.badges .tag { margin-left: 0; }
</style>
