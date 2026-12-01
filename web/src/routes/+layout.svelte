<script lang="ts">
	import '../app.css';
	let { children } = $props();
</script>

<a class="skip" href="#main">Skip to content</a>
<header class="site">
	<a class="brand" href="/">xenosynthesis</a>
	<nav aria-label="Main">
		<a href="/docs">Docs</a>
		<a href="/dashboard">Account</a>
	</nav>
</header>
<main id="main">
	{@render children()}
</main>
<footer class="site">
	<span>xenosynthesis</span>
	<a href="/privacy">Privacy</a>
	<a href="/terms">Terms</a>
</footer>
