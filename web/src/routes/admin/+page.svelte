<script lang="ts">
	let { data, form } = $props();
	const day = (s: number | null) => (s ? new Date(s * 1000).toISOString().slice(0, 10) : 'none');
</script>

<svelte:head>
	<title>Admin - xenosynthesis</title>
	<meta name="robots" content="noindex" />
</svelte:head>

<h1>Admin</h1>

<section class="card" aria-labelledby="inv">
	<h2 id="inv">Invitation codes</h2>
	{#if form?.code}
		<div class="notice ok" role="status">
			New code, shown once:<br /><code class="code-big">{form.code}</code>
		</div>
	{/if}
	{#if form?.message}<div class="notice error" role="alert">{form.message}</div>{/if}
	<form method="POST" action="?/invite">
		<label for="max_uses">Max uses</label>
		<input id="max_uses" name="max_uses" type="number" min="1" max="1000" value="1" required />
		<label for="days">Expires after (days, 0 for never)</label>
		<input id="days" name="days" type="number" min="0" max="365" value="14" required />
		<p><button type="submit">Create code</button></p>
	</form>
	<h3>Existing</h3>
	<table>
		<thead><tr><th scope="col">Ref</th><th scope="col">Uses</th><th scope="col">Expires</th><th scope="col">Created</th></tr></thead>
		<tbody>
			{#each data.invites as i (i.ref + i.created_at)}
				<tr><td><code>{i.ref}</code></td><td>{i.uses}/{i.max_uses}</td><td>{day(i.expires_at)}</td><td>{day(i.created_at)}</td></tr>
			{:else}
				<tr><td colspan="4" class="muted">None.</td></tr>
			{/each}
		</tbody>
	</table>
</section>

<section class="card" aria-labelledby="usr">
	<h2 id="usr">Users (first 200)</h2>
	<table>
		<thead><tr><th scope="col">Email</th><th scope="col">Joined</th><th scope="col">Tenant</th></tr></thead>
		<tbody>
			{#each data.users as u (u.id)}
				<tr><td>{u.email}</td><td>{day(u.created_at)}</td><td>{u.tenant ?? 'none'}</td></tr>
			{/each}
		</tbody>
	</table>
</section>

<section class="card" aria-labelledby="ten">
	<h2 id="ten">Tenants</h2>
	<table>
		<thead><tr><th scope="col">Id</th><th scope="col">Status</th><th scope="col">Source</th><th scope="col">Endpoint</th><th scope="col">Created</th></tr></thead>
		<tbody>
			{#each data.tenants as t (t.id)}
				<tr><td><code>{t.id.slice(0, 8)}</code></td><td>{t.status}</td><td>{t.source}</td><td>{t.endpoint ?? 'none'}</td><td>{day(t.created_at)}</td></tr>
			{:else}
				<tr><td colspan="5" class="muted">None.</td></tr>
			{/each}
		</tbody>
	</table>
</section>
