<script lang="ts">
	import { api } from '#lib/api/client.js';
	import type { User } from '#lib/api/types/User.js';

	const me = api<User>('/me');
</script>

<main style="padding: var(--space-10); max-width: var(--content-max); margin: 0 auto">
	<h1 style="font-size: var(--text-2xl)">testlab</h1>
	{#await me}
		<p style="color: var(--muted-foreground)">Connecting to labd…</p>
	{:then user}
		<p>Signed in as <strong>{user.display_name}</strong> ({user.role}).</p>
	{:catch err}
		<p style="color: var(--status-error-text)">{err.message}</p>
	{/await}
</main>
