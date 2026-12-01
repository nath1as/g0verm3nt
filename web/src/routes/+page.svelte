<svelte:head>
	<title>xenosynthesis: minds for hire</title>
	<meta name="description" content="Minds for hire. golem is a terminal client for a long-running AI mind. Early access, by invitation." />
</svelte:head>

<h1>Minds for hire.</h1>
<p class="lead">A mind that stays, and a terminal that gives it hands.</p>
<p class="lead">
	<strong>xenosynthesis</strong> is building a long-running AI mind that keeps its own memory, and
	<strong>golem</strong>, the terminal client you use to talk to it and let it work on your machine.
</p>

<div class="notice">
	<strong>Early access.</strong> Accounts are open. Hosting is not live yet: nobody has a hosted mind today.
	Hosted access will start with invitations.
</div>

<h2>How it works</h2>
<ol>
	<li>
		<strong>The mind runs on our servers</strong> <span class="tag">coming</span><br />
		It is a daemon that keeps its history between sessions. Hosting it for you is not live yet.
	</li>
	<li>
		<strong>The hands are on your machine.</strong><br />
		golem runs in your terminal. Tools such as reading and editing files run there, not on our servers.
	</li>
	<li>
		<strong>The model is your own provider.</strong><br />
		You enter your model provider's key in golem. It goes to your daemon and never passes through this website.
	</li>
</ol>

<h2>What exists today</h2>
<ul>
	<li>golem, the terminal client, and the protocol it speaks to the daemon (built from source).</li>
	<li>This site: sign-in, a dashboard, and device approval for <code>golem login</code>.</li>
</ul>
<p class="muted">Not built yet: hosted minds, packaged golem downloads, billing.</p>

<p><a class="btn" href="/signin">Sign in or create an account</a> <a class="btn secondary" href="/docs">Read the docs</a></p>
