<script lang="ts">
	import { enhance } from '$app/forms';
	let { data, form } = $props();
	const errors: Record<string, string> = {
		oauth: 'That sign-in did not complete. Try again or use the email link.',
		confirm: 'That sign-in link did not work. It may have expired or been used. Request a new one.'
	};
</script>

<svelte:head>
	<title>Sign in - xenosynthesis</title>
	{#if data.siteKey}
		<script src="https://challenges.cloudflare.com/turnstile/v0/api.js" async defer></script>
	{/if}
</svelte:head>

<h1>Sign in</h1>

{#if !data.configured}
	<div class="notice error" role="alert">
		<strong>Sign-in is not configured on this server.</strong> No Supabase project is connected. See the README
		for how to connect one.
	</div>
{:else}
	<p class="muted">Signing in for the first time creates your account. There are no passwords.</p>

	{#if data.error && errors[data.error]}
		<div class="notice error" role="alert">{errors[data.error]}</div>
	{/if}
	{#if form?.sent}
		<div class="notice ok" role="status">
			If that address can receive mail, a sign-in link is on its way. It works once. Check your spam folder if
			it does not arrive.
		</div>
	{:else if form?.message}
		<div class="notice error" role="alert">{form.message}</div>
	{/if}

	<section class="card" aria-labelledby="email-h">
		<h2 id="email-h">Email link</h2>
		<form method="POST" action="?/email" use:enhance>
			<input type="hidden" name="next" value={data.next} />
			<label for="email">Email address</label>
			<input id="email" name="email" type="email" autocomplete="email" required />
			{#if data.siteKey}
				<div class="cf-turnstile" data-sitekey={data.siteKey} style="margin-top: 0.75rem"></div>
				<p class="muted">The bot check needs JavaScript.</p>
			{/if}
			<p><button type="submit">Send sign-in link</button></p>
		</form>
	</section>

	<section class="card" aria-labelledby="oauth-h">
		<h2 id="oauth-h">Or continue with</h2>
		<form method="POST" action="?/oauth" class="row">
			<input type="hidden" name="next" value={data.next} />
			<button type="submit" name="provider" value="google" class="secondary">Google</button>
			<button type="submit" name="provider" value="github" class="secondary">GitHub</button>
		</form>
		<p class="muted">An account is matched by verified email address, so all three ways reach the same account.</p>
	</section>
{/if}
