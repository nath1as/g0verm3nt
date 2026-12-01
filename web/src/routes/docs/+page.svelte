<svelte:head>
	<title>Docs - xenosynthesis</title>
</svelte:head>

<h1>Docs</h1>
<p class="lead">How to get golem running. Anything marked <span class="tag">coming</span> is not built yet.</p>

<h2>Install golem</h2>
<p>
	There are no packaged downloads yet <span class="tag">coming</span>. golem is a Rust program that you
	build from source with <code>cargo</code>, from its own folder in the repository:
</p>
<pre><code>cd golem
cargo build --release</code></pre>

<h2><code>golem login</code> <span class="tag">coming</span></h2>
<p>
	The website side is built: golem will ask this site for a device code, you open the link it prints,
	check that the code matches, and approve. The <code>golem login</code> command itself is not built yet.
</p>
<ol>
	<li><a href="/signin">Create an account</a> or sign in.</li>
	<li>Run <code>golem login</code>. It prints a code like <code>BCDF-GHJK</code> and a link.</li>
	<li>Open the link, compare the code with your terminal, and choose Approve.</li>
	<li>golem keeps a long-lived token in <code>~/.config/golem/credentials.json</code> (file mode <code>0600</code>). You can revoke the device from your dashboard at any time.</li>
</ol>

<h2>Connecting a model provider <span class="tag">coming</span></h2>
<p>
	You will enter your provider's API key inside golem, and it will go to the daemon. This website never
	asks for it and never sees it.
</p>

<h2>Hosted minds <span class="tag">coming</span></h2>
<p>
	Hosting is not live. An account with an invitation code gets a hosted slot recorded on the dashboard, but
	it has no address to connect to until hosting exists.
</p>
