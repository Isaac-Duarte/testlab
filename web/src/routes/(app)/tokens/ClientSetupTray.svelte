<script lang="ts">
	// Interactive MCP & labctl client setup recipes on /tokens.
	import type { TokenScope } from '#lib/api/types/TokenScope.js';
	import {
		buildClientSetupGuide,
		buildClientSetupMarkdown,
		CLIENT_SETUP_OPTIONS,
		mcpEndpointUrl,
		type ClientSetupId
	} from '#lib/domain/token-client-setup.js';
	import CmdBox from '#lib/ui/CmdBox.svelte';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	let {
		baseUrl,
		scopes,
		machinePrefix = null,
		tokenName = null,
		embedded = false,
		onclose
	}: {
		baseUrl: string;
		scopes?: readonly TokenScope[];
		machinePrefix?: string | null;
		tokenName?: string | null;
		embedded?: boolean;
		onclose?: () => void;
	} = $props();

	let clientId = $state<ClientSetupId>('claude-code');
	const context = $derived({ baseUrl, scopes, machinePrefix, tokenName });
	const guide = $derived(buildClientSetupGuide(clientId, context));
	const markdownGuide = $derived(buildClientSetupMarkdown(clientId, context));
	const endpoint = $derived(mcpEndpointUrl(baseUrl));
</script>

{#snippet body()}
	<div class="stack g-6 min-0">
		<div class="between g-10">
			{#if !embedded}
				<h2 id="client-setup-t" class="sec-title">Connect a client</h2>
			{:else}
				<h3 id="minted-client-setup-t" class="semi sm">Connect a client</h3>
			{/if}
			<div class="row g-8">
				<CopyButton
					text={markdownGuide}
					toastLabel="Markdown setup guide"
					label="Copy Markdown guide"
					class="btn btn-sec btn-sm"
				/>
				{#if onclose}
					<button type="button" class="btn btn-gh btn-sm" onclick={onclose}>Close</button>
				{/if}
			</div>
		</div>
		<p class="sm muted wrap-any">
			Endpoint <code class="mono">{endpoint}</code> · {guide.summary}
		</p>
	</div>

	<div class="row g-8">
		<Segmented
			bind:value={clientId}
			options={CLIENT_SETUP_OPTIONS}
			label="Client setup recipe"
			wrap
		/>
	</div>

	<div class="stack g-12 min-0">
		{#each guide.snippets as s (s.id)}
			<CmdBox title={s.title} code={s.code} />
		{/each}
	</div>

	{#if guide.notes.length > 0}
		<ul class="setup-notes stack g-4 xs muted">
			{#each guide.notes as note (note)}
				<li class="wrap-any">{note}</li>
			{/each}
		</ul>
	{/if}
{/snippet}

{#if embedded}
	<div
		id="minted-client-setup"
		class="divider-top stack g-14 tray-in min-0"
		role="region"
		aria-labelledby="minted-client-setup-t"
	>
		{@render body()}
	</div>
{:else}
	<section
		id="client-setup-tray"
		class="card pad stack g-14 tray-in min-0"
		aria-labelledby="client-setup-t"
	>
		{@render body()}
	</section>
{/if}

<style>
	.setup-notes {
		margin: 0;
		padding-left: 18px;
	}
</style>
