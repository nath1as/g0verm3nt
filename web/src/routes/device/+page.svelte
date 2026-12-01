<script lang="ts">
	let { data, form } = $props();
</script>

<svelte:head>
	<title>Approve a device - xenosynthesis</title>
	<meta name="robots" content="noindex" />
</svelte:head>

<h1>Approve a device</h1>

{#if form?.decided === 'approve'}
	<div class="notice ok" role="status">Approved. golem will finish signing in on its own. You can close this page.</div>
{:else if form?.decided === 'deny'}
	<div class="notice" role="status">Denied. Nothing was signed in.</div>
{:else}
	{#if form?.message}
		<div class="notice error" role="alert">{form.message}</div>
	{/if}

	{#if data.pending}
		<p>A program is asking to sign in to your account as:</p>
		<p><strong>{data.pending.client_name}</strong></p>
		<p>Its code is:</p>
		<p class="code-big" aria-label="Code {data.pending.user_code}">{data.pending.user_code}</p>
		<p>Approve only if this exact code is showing in your terminal.</p>
		<form method="POST" class="row">
			<input type="hidden" name="code" value={data.pending.user_code} />
			<button type="submit" name="decision" value="approve">Approve</button>
			<button type="submit" name="decision" value="deny" class="danger">Deny</button>
		</form>
	{:else}
		{#if data.tried}
			<div class="notice error" role="alert">
				{data.limited ? 'Too many tries. Wait a while.' : 'That code was not found or has expired. Run golem login again.'}
			</div>
		{/if}
		<form method="GET">
			<label for="code">Code from your terminal</label>
			<input id="code" name="code" value={data.code ?? ''} autocomplete="off" autocapitalize="characters" spellcheck="false" placeholder="XXXX-XXXX" required />
			<p><button type="submit">Continue</button></p>
		</form>
	{/if}
{/if}
