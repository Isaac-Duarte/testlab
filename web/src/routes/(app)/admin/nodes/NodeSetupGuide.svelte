<script lang="ts">
	// Reusable host prerequisites & package setup guide for Linux KVM and macOS Tart workers.
	import { untrack } from 'svelte';
	import {
		buildNodeSetupMarkdown,
		buildNodeSetupSteps,
		defaultDistroForProvider,
		getNodeSetupRecipe,
		NODE_SETUP_DISTRO_OPTIONS,
		splitInlineCode,
		type NodeSetupDistroId,
		type NodeSetupProvider
	} from '#lib/domain/node-setup-guide.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	let {
		providerHint = '',
		serverUrl,
		embedded = false,
		onclose
	}: {
		providerHint?: '' | NodeSetupProvider;
		serverUrl?: string;
		embedded?: boolean;
		onclose?: () => void;
	} = $props();

	let distro = $state<NodeSetupDistroId>(defaultDistroForProvider(untrack(() => providerHint)));

	$effect(() => {
		const hint = providerHint;
		if (!hint) return;
		const current = untrack(() => distro);
		const next = defaultDistroForProvider(hint, current);
		if (next !== current) {
			distro = next;
		}
	});

	const resolvedServerUrl = $derived(
		serverUrl ??
			(typeof window !== 'undefined' ? window.location.origin : 'https://testlab.example.com')
	);
	const recipe = $derived(getNodeSetupRecipe(distro));
	const steps = $derived(buildNodeSetupSteps(distro, { serverUrl: resolvedServerUrl }));
	const markdown = $derived(buildNodeSetupMarkdown(distro, { serverUrl: resolvedServerUrl }));
</script>

{#snippet prose(text: string)}
	<!-- prettier-ignore -->
	{#each splitInlineCode(text) as seg, idx (idx)}{#if seg.code}<code class="mono">{seg.text}</code>{:else}{seg.text}{/if}{/each}
{/snippet}

{#snippet body()}
	<div class="between g-10">
		<Segmented
			bind:value={distro}
			options={NODE_SETUP_DISTRO_OPTIONS}
			label="Worker host platform"
			wrap
		/>
		<CopyButton
			text={markdown}
			toastLabel="{recipe.label} setup guide"
			label="Copy Markdown guide"
			class="btn btn-sec btn-sm"
		/>
	</div>

	<div class="row g-6 xs muted">
		<span class="chip mono">{recipe.provider}</span>
		<span class="chip mono">{recipe.packageManager}</span>
		<span class="min-0 wrap-any">{recipe.summary}</span>
	</div>

	<div class="stack g-12">
		{#each steps as step (step.id)}
			<div class="stack g-6 min-0">
				<p class="xs muted wrap-any">
					{@render prose(step.summary)}
				</p>
				<div class="cmdbox">
					<div class="cmdbox-head setup-cmd-head">
						<span class="min-0 wrap-any">{step.title}</span>
						<div class="row g-6 setup-cmd-actions">
							{#if step.downloadHref}
								<a
									class="btn btn-sm cmdbox-copy"
									href={step.downloadHref}
									download={step.downloadFilename}
								>
									<Icon name="download" size={12} />
									{step.downloadLabel ?? 'Download'}
								</a>
							{/if}
							<CopyButton
								text={step.command}
								toastLabel={step.copyLabel}
								label="Copy"
								ariaLabel="Copy {step.ariaLabel}"
								class="btn btn-sm cmdbox-copy"
							/>
						</div>
					</div>
					<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
					<pre
						class="cmd setup-cmd"
						tabindex="0"
						role="region"
						aria-label={step.ariaLabel}>{step.command}</pre>
				</div>
			</div>
		{/each}
	</div>

	<div class="note info setup-notes">
		<Icon name="info" size={16} />
		<ul class="plain stack g-6 min-0">
			{#each recipe.notes as note, idx (idx)}
				<li class="xs wrap-any">{@render prose(note)}</li>
			{/each}
		</ul>
	</div>
{/snippet}

{#if embedded}
	<div
		class="stack g-12 tray-in setup-embedded"
		role="region"
		aria-label="Host prerequisites and packages"
	>
		{@render body()}
	</div>
{:else}
	<section class="card pad stack g-14 tray-in" aria-labelledby="setup-guide-title">
		<div class="guide-head">
			<div class="min-0">
				<h2 id="setup-guide-title" class="sec-title">Node setup &amp; prerequisites</h2>
				<p class="sm muted" style="margin-top:2px">
					Install hypervisor packages, enable host services, and run <code class="mono">
						lab-node doctor
					</code> before joining a worker.
				</p>
			</div>
			{#if onclose}
				<button
					type="button"
					class="btn btn-gh btn-sm btn-icon close-btn"
					aria-label="Close setup guide"
					onclick={onclose}
				>
					<Icon name="x" size={16} />
				</button>
			{/if}
		</div>
		{@render body()}
	</section>
{/if}

<style>
	.guide-head {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 12px;
		flex-wrap: nowrap;
	}
	.close-btn {
		flex: none;
	}
	.setup-embedded {
		padding: 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: color-mix(in srgb, var(--muted) 35%, var(--card));
	}
	.setup-cmd-head {
		flex-wrap: wrap;
	}
	.setup-cmd-actions {
		flex: none;
		margin-left: auto;
	}
	.setup-cmd:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: -2px;
	}
	.setup-notes {
		align-items: flex-start;
	}
</style>
