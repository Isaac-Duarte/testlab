<script lang="ts">
	// Recordings tab on the machine detail page: lists captured `.guac` sessions, opens the
	// in-browser Guacamole player, downloads raw `.guac` files, and lets owners/admins delete them.
	import type { CreateQueryResult } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import type { ConsoleRecording } from '#lib/api/types/ConsoleRecording.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { formatRecordingDuration } from '#lib/console/recording-player.js';
	import { deleteRecording } from '#lib/data/actions.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { dateTime, diskSize, utcTitle } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import RecordingPlayer from './RecordingPlayer.svelte';

	let {
		m,
		canUse,
		canManage,
		query
	}: {
		m: Machine;
		canUse: boolean;
		canManage: boolean;
		query: CreateQueryResult<ConsoleRecording[]>;
	} = $props();

	const session = getSession();
	const list = $derived(query.data ?? []);

	let active = $state<ConsoleRecording | null>(null);
	let deleting = $state<ConsoleRecording | null>(null);
	let deleteOpen = $state(false);
	let busyDelete = $state(false);

	// Close the player if the currently selected recording was deleted.
	$effect(() => {
		if (active && !list.some((r) => r.id === active?.id)) {
			active = null;
		}
	});

	async function confirmDelete() {
		if (!deleting) return;
		busyDelete = true;
		const id = deleting.id;
		const ok = await deleteRecording(m.id, id);
		busyDelete = false;
		if (ok) {
			if (active?.id === id) active = null;
			deleteOpen = false;
			deleting = null;
		}
	}
</script>

<div class="stack" style="gap:18px">
	{#if active && canUse}
		<div class="tray-in">
			<RecordingPlayer recording={active} onclose={() => (active = null)} />
		</div>
	{/if}

	<section class="card pad stack" style="gap:16px" aria-labelledby="recs-t">
		<div class="rec-head">
			<div>
				<h2 id="recs-t" class="sec-title">Recordings</h2>
				<p class="sm muted" style="margin-top:2px">Newest first.</p>
			</div>
			{#if canUse && m.state === 'running'}
				<a class="btn btn-sec" href="/machines/{m.id}/console?record=1">
					<Icon name="record" size={14} />Record session
				</a>
			{/if}
		</div>

		{#if query.isPending}
			<div class="stack" style="gap:10px" aria-busy="true">
				<Skeleton h="48px" r="8px" />
				<Skeleton h="48px" r="8px" />
			</div>
		{:else if query.isError}
			<ErrorNote
				error={query.error}
				context="Couldn’t load recordings"
				onretry={() => query.refetch()}
			/>
		{:else if list.length === 0}
			<p class="sm muted">
				No recordings yet. Start one with Record session or from the console toolbar.
			</p>
		{:else}
			<ul class="rec-list">
				{#each list as r, idx (r.id)}
					{@const live = r.ended_at === null}
					{@const isPlaying = active?.id === r.id}
					<li class="rec-row reveal-rise" class:selected={isPlaying} style="--i:{idx}">
						<div class="rec-meta min-0">
							<div class="row g-8">
								<span class="rec-date" title={utcTitle(r.started_at)}>
									{dateTime(r.started_at)}
								</span>
								<span class="chip">{r.protocol.toUpperCase()}</span>
								{#if live}
									<span class="chip accent"><StatusShape shape="circle" size={8} />Recording</span>
								{:else}
									<span class="sm muted num">{formatRecordingDuration(r.duration_secs)}</span>
								{/if}
								{#if r.capped}
									<span class="chip warn">
										<StatusShape shape="triangle" size={8} />Size limit reached
									</span>
								{/if}
							</div>
							<div class="sm muted rec-sub">
								<span>By {session.nameOfLogin(r.started_by)}</span>
								<span aria-hidden="true">·</span>
								<span class="num">{diskSize(r.size_bytes)}</span>
							</div>
						</div>
						<div class="row g-6 rec-actions">
							{#if canUse && !live}
								<button
									type="button"
									class="btn btn-sec btn-sm"
									onclick={() => (active = isPlaying ? null : r)}
								>
									<Icon name="play" size={14} />{isPlaying ? 'Hide player' : 'Play'}
								</button>
								<a
									class="btn btn-gh btn-sm"
									href={api.recordingStreamUrl(r.id, true)}
									download
									aria-label="Download recording"
								>
									<Icon name="download" size={14} />Download
								</a>
							{/if}
							{#if canManage && !live}
								<button
									type="button"
									class="btn btn-red btn-sm"
									onclick={() => {
										deleting = r;
										deleteOpen = true;
									}}
									aria-label="Delete recording"
								>
									<Icon name="trash" size={14} />Delete
								</button>
							{/if}
						</div>
					</li>
				{/each}
			</ul>
		{/if}
	</section>
</div>

<Dialog
	bind:open={deleteOpen}
	alert
	title="Delete recording?"
	description="This removes the recording file permanently."
>
	{#if deleting}
		<p class="sm muted">
			Recording from {dateTime(deleting.started_at)} ({diskSize(deleting.size_bytes)}) will be
			deleted.
		</p>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-sec" onclick={() => (deleteOpen = false)}>Cancel</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={busyDelete}
			onclick={() => void confirmDelete()}
		>
			{busyDelete ? 'Deleting…' : 'Delete recording'}
		</button>
	{/snippet}
</Dialog>

<style>
	.rec-head {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 12px;
		flex-wrap: wrap;
	}
	.rec-list {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.rec-row {
		position: relative;
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 12px;
		flex-wrap: wrap;
		padding: 12px 14px 12px 16px;
		border: 1px solid var(--border);
		border-radius: 10px;
		background: var(--card);
		transition:
			background var(--duration-fast) var(--ease-snappy),
			border-color var(--duration-fast) var(--ease-snappy);
	}
	.rec-row::before {
		content: '';
		position: absolute;
		left: 3px;
		top: 10px;
		bottom: 10px;
		width: 2.5px;
		border-radius: 9999px;
		background: var(--primary);
		opacity: 0;
		transform: scaleY(0.35);
		transition:
			opacity var(--duration-fast) var(--ease-snappy),
			transform var(--t-mid) var(--ease-spring);
	}
	.rec-row:hover {
		background: var(--hover);
	}
	.rec-row.selected {
		background: var(--accent);
		border-color: var(--input);
	}
	.rec-row.selected::before {
		opacity: 1;
		transform: scaleY(1);
	}
	@media (prefers-reduced-motion: reduce) {
		.rec-row,
		.rec-row::before {
			transition: none;
		}
	}
	.rec-meta {
		display: flex;
		flex-direction: column;
		gap: 4px;
	}
	.rec-date {
		font-weight: 600;
		font-size: 13.5px;
	}
	.rec-sub {
		display: flex;
		gap: 6px;
		align-items: center;
	}
	.rec-actions {
		flex-shrink: 0;
	}
</style>
