<script lang="ts">
	// Collapsible Agent & CLI helper inside the Machine Details card.
	// Provides a 1-click secret-free Markdown agent brief, machine ID copy, and OS-tailored labctl commands.
	import type { Machine } from '#lib/api/types/Machine.js';
	import {
		buildMachineAgentMarkdown,
		buildMachineCliSnippets
	} from '#lib/domain/machine-agent-brief.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		m,
		snapshotCount
	}: {
		m: Machine;
		snapshotCount?: number;
	} = $props();

	let open = $state(false);
	const baseUrl =
		typeof window !== 'undefined' ? window.location.origin : 'https://testlab.example.com';

	const markdownBrief = $derived(
		buildMachineAgentMarkdown({
			machine: m,
			snapshotCount,
			baseUrl
		})
	);
	const snippets = $derived(buildMachineCliSnippets(m));
</script>

<div class="agent-box stack g-12 min-0">
	<div class="between g-8">
		<button
			type="button"
			class="disclosure-btn"
			aria-expanded={open}
			aria-controls="machine-agent-tray-{m.id}"
			onclick={() => (open = !open)}
		>
			<span>Agent &amp; CLI</span>
			<Icon name="chevronDown" size={14} />
		</button>
		<CopyButton
			text={markdownBrief}
			toastLabel="Agent brief"
			label="Copy brief"
			ariaLabel="Copy brief for {m.name}"
			class="btn btn-gh btn-sm"
		/>
	</div>

	{#if open}
		<div
			id="machine-agent-tray-{m.id}"
			class="stack g-12 tray-in min-0"
			role="region"
			aria-label="Agent brief and CLI commands"
		>
			<div class="between g-8 id-row">
				<div class="stack g-2 min-0">
					<span class="xs muted">Machine ID</span>
					<code class="mono xs wrap-any">{m.id}</code>
				</div>
				<CopyButton
					text={m.id}
					toastLabel="Machine ID"
					label="Copy ID"
					ariaLabel="Copy ID for {m.name}"
					class="btn btn-sec btn-sm"
				/>
			</div>

			<p class="xs muted">
				Copy brief exports OS, state, network, installed packs, and MCP/CLI hints without guest
				passwords.
			</p>

			<div class="stack g-10 min-0">
				{#each snippets as s (s.id)}
					<div class="cmdbox">
						<div class="cmdbox-head">
							<span class="medium wrap-any min-0">{s.label}</span>
							<CopyButton
								text={s.command}
								toastLabel={s.label}
								class="btn btn-sm cmdbox-copy"
								ariaLabel="Copy {s.label}"
							/>
						</div>
						<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
						<pre class="cmd" tabindex="0" role="region" aria-label={s.label}>{s.command}</pre>
					</div>
				{/each}
			</div>
		</div>
	{/if}
</div>

<style>
	.agent-box {
		margin-top: 4px;
		padding-top: 12px;
		border-top: 1px solid var(--border);
	}
	.id-row {
		padding: 8px 10px;
		border-radius: var(--radius-md);
		background: var(--muted);
		border: 1px solid var(--border);
	}
</style>
