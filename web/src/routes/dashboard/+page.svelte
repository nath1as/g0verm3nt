<script lang="ts">
	let { data, form } = $props();
	const day = (s: number | null) => (s ? new Date(s * 1000).toISOString().slice(0, 10) : 'never');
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
		<p class="muted">No devices. golem appears here after you approve it from <code>golem login</code> (the command is not built yet).</p>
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
		This deletes your account and signs out and revokes every device. If you have a hosted slot, a deletion request is
		recorded for the hosting side. It cannot be undone.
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
</style>
