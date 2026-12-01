<script lang="ts">
	let { data, form } = $props();
</script>

<svelte:head>
	<title>Confirm sign-in - xenosynthesis</title>
	<meta name="robots" content="noindex" />
	<meta name="referrer" content="no-referrer" />
</svelte:head>

<h1>Confirm sign-in</h1>

{#if form?.message}
	<div class="notice error" role="alert">{form.message}</div>
{/if}

{#if data.tokenHash}
	<p>Press the button to finish signing in on this device.</p>
	<form method="POST">
		<input type="hidden" name="token_hash" value={data.tokenHash} />
		<input type="hidden" name="type" value={data.type} />
		<button type="submit">Sign in</button>
	</form>
{:else}
	<div class="notice error" role="alert">This link is incomplete. <a href="/signin">Request a new one.</a></div>
{/if}
