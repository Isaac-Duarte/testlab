<script lang="ts">
	// Profile list: read-only cards for members, selectable sidebar tiles for admins.
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import { AGENT_OSES, methodLabel } from '#lib/domain/agent.js';
	import { plural } from '#lib/domain/format.js';

	let {
		list,
		isAdmin,
		selectedId = undefined,
		isNew = false,
		draftName = '',
		onpick
	}: {
		list: AgentProfile[];
		isAdmin: boolean;
		selectedId?: string;
		isNew?: boolean;
		draftName?: string;
		onpick?: (id: string) => void;
	} = $props();

	const tileLine = (p: AgentProfile) =>
		AGENT_OSES.filter((o) => p.methods[o.key].method !== 'off')
			.map((o) => o.name)
			.join(', ') || 'No systems yet';
</script>

{#if !isAdmin}
	{#if list.length === 0}
		<p class="muted">
			No agent profiles yet. Machines are created without the agent until an admin adds one.
		</p>
	{:else}
		<ul class="stack g-10 member-list" aria-label="Profiles">
			{#each list as p (p.id)}
				<li class="card pad stack g-8">
					<span class="tile-title">{p.name}</span>
					<span class="row g-6">
						{#each AGENT_OSES as o (o.key)}
							<span class="chip {p.methods[o.key].method === 'off' ? '' : 'ok'}">
								{o.name}: {methodLabel(p.methods[o.key].method).toLowerCase()}
							</span>
						{/each}
					</span>
				</li>
			{/each}
		</ul>
		<p class="sm muted member-hint">Choose one when creating a machine or on its Agent tab.</p>
	{/if}
{:else}
	<section aria-label="Profiles" class="stack g-10 admin-list">
		{#each list as p (p.id)}
			{@const sub = `${p.tenant ? `${p.tenant}, ` : ''}${tileLine(p)}`}
			<button
				type="button"
				class="tile profile-tile"
				aria-pressed={!isNew && p.id === selectedId}
				onclick={() => onpick?.(p.id)}
			>
				<span class="tile-title">{p.name}</span>
				<span class="sm muted tile-sub" title={sub}>{sub}</span>
				<span class="xs muted">
					{p.machines ? `Used by ${plural(p.machines, 'machine')}` : 'Not used yet'}
				</span>
			</button>
		{:else}
			{#if !isNew}<p class="sm muted">
					No profiles yet. Create one to install the agent on new machines.
				</p>{/if}
		{/each}
		{#if isNew}
			<button type="button" class="tile profile-tile" aria-pressed="true">
				<span class="tile-title">{draftName.trim() || 'New profile'}</span>
				<span class="xs muted">Not saved yet</span>
			</button>
		{/if}
		<div class="note">
			<span>
				Changes apply to new installs only. To move an existing machine, use Reinstall on its Agent
				tab.
			</span>
		</div>
	</section>
{/if}

<style>
	.member-list {
		max-width: 720px;
		list-style: none;
		padding: 0;
		margin: 0;
	}
	.member-hint {
		margin-top: 12px;
	}
	.admin-list {
		flex: 1 1 280px;
		max-width: min(360px, 100%);
		min-width: 0;
	}
	.profile-tile {
		gap: 4px;
		min-width: 0;
		overflow: hidden;
	}
	.tile-sub {
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		max-width: 100%;
	}
	.tile-title {
		font-weight: 600;
		font-size: 15px;
	}
</style>
