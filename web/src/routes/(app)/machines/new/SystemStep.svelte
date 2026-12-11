<script lang="ts">
	// Step 1 of the new-machine wizard: pick an operating system and, when custom base
	// images exist for it, choose whether to start fresh or clone from a base image.
	import { RadioGroup } from 'bits-ui';
	import type { Image } from '#lib/api/types/Image.js';
	import type { OsChoice } from '#lib/domain/catalog.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import OsTile from '#lib/ui/OsTile.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	let {
		osId = $bindable(),
		basePick = $bindable(),
		os,
		osGroups,
		bases,
		loading,
		error,
		isAdmin,
		nameOf,
		onretry
	}: {
		osId: string;
		basePick: string;
		os: OsChoice;
		osGroups: { group: string; choices: OsChoice[] }[];
		bases: Image[];
		loading: boolean;
		error: unknown;
		isAdmin: boolean;
		nameOf: (userId: string | null | undefined, fallback?: string) => string;
		onretry: () => void;
	} = $props();
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Choose an operating system</h2>
</div>

{#if error}
	<ErrorNote {error} context="Couldn’t load the list of systems" {onretry} />
{:else if loading}
	<div class="tile-grid" aria-busy="true">
		{#each [1, 2, 3, 4] as i (i)}<Skeleton h="130px" r="10px" />{/each}
	</div>
	<span class="sr-only" role="status">Loading the list of systems…</span>
{:else if osGroups.length === 0}
	<div class="note info" role="note">
		<Icon name="info" />
		<span>
			<b class="semi">No operating systems are available yet.</b>
			{#if isAdmin}
				Prepare a base image on <a href="/images">Images</a> first. Ubuntu Server takes a few minutes.
			{:else}
				Ask an admin to prepare a base image on the Images page.
			{/if}
		</span>
	</div>
{:else}
	<RadioGroup.Root bind:value={osId} class="stack g-20" aria-label="Operating system">
		{#each osGroups as { group: g, choices: inGroup } (g)}
			<div class="stack g-10" role="group" aria-labelledby="grp-{g.replace(/\W+/g, '-')}">
				<h3 id="grp-{g.replace(/\W+/g, '-')}" class="sm group-title">{g}</h3>
				<div class="tile-grid">
					{#each inGroup as choice (choice.id)}
						<OsTile {choice} />
					{/each}
				</div>
			</div>
		{/each}
	</RadioGroup.Root>
	{#if bases.length && !os.unavailable}
		<div class="stack g-10 divider-top base-section">
			<h3 id="base-t" class="sm group-title">Start from</h3>
			<RadioGroup.Root bind:value={basePick} aria-labelledby="base-t" class="base-grid">
				<RadioGroup.Item value="" class="tile">
					<span class="tile-top">
						<span class="tile-title">Fresh {os.name}</span><span class="radio">
							<span></span>
						</span>
					</span>
					<span class="sm muted">The catalog base image: a new install, nothing added.</span>
				</RadioGroup.Item>
				{#each bases as b (b.id)}
					<RadioGroup.Item value={b.id} class="tile">
						<span class="tile-top">
							<span class="tile-title wrap-any">{b.name}</span><span class="radio">
								<span></span>
							</span>
						</span>
						{#if b.custom?.description}<span class="sm wrap-any">{b.custom.description}</span>{/if}
						<span class="xs muted wrap-any">
							Made from {b.custom?.source_machine_name} by {nameOf(
								b.custom?.created_by,
								b.custom?.created_by_login
							)}.{b.baked_packs.length > 0
								? ` Includes ${b.baked_packs.map((p) => p.pack_slug).join(', ')}.`
								: ''}
						</span>
					</RadioGroup.Item>
				{/each}
			</RadioGroup.Root>
			<span class="help">
				Base images made from machines keep their apps, files and settings. Each new machine still
				gets its own name and password.
			</span>
		</div>
	{/if}
{/if}

<style>
	.step-heading {
		font-size: 22px;
		line-height: 28px;
	}
	.group-title {
		font-family: var(--font-sans);
		letter-spacing: 0;
		color: var(--muted-foreground);
	}
	.tile-grid,
	.base-section :global(.base-grid) {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(220px, 1fr));
		gap: 12px;
	}
	.tile-top {
		display: flex;
		justify-content: space-between;
		width: 100%;
		gap: 8px;
	}
	.tile-title {
		font-weight: 600;
		font-size: 15px;
	}
</style>
