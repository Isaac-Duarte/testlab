<script lang="ts">
	// Inline remote diagnostics tray inside a node card: runs `POST /api/nodes/{id}/doctor`
	// and shows pass/warn/fail check rows with remediation hints.
	import { onMount } from 'svelte';
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeDoctorResponse } from '#lib/api/types/NodeDoctorResponse.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { dateTime, utcTitle } from '#lib/domain/format.js';
	import { doctorStatusLook } from '#lib/domain/nodes.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		node,
		onclose
	}: {
		node: NodeInfo;
		onclose: () => void;
	} = $props();

	let busy = $state(false);
	let result = $state<NodeDoctorResponse | null>(null);
	let error = $state<unknown>(null);

	async function runDoctor() {
		if (busy) return;
		busy = true;
		error = null;
		try {
			result = await nodesApi.doctor(node.id);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	onMount(() => {
		void runDoctor();
	});

	const summaryLook = $derived(
		!result
			? null
			: result.exit_code === 0
				? doctorStatusLook('pass')
				: result.exit_code === 1
					? doctorStatusLook('warn')
					: doctorStatusLook('fail')
	);
</script>

<div
	class="doctor-tray divider-top stack g-12 tray-in"
	role="region"
	aria-labelledby="doc-title-{node.id}"
>
	<div class="tray-head">
		<div class="stack g-2 min-0">
			<div class="row g-8">
				<h3 id="doc-title-{node.id}" class="sm semi">Diagnostics</h3>
				{#if summaryLook && result}
					<StatusBadge look={summaryLook} />
				{/if}
			</div>
			<p class="xs muted">
				{#if result}
					{result.summary} ·
					<span title={utcTitle(result.checked_at)}>{dateTime(result.checked_at)}</span>
				{:else}
					Checks hypervisor, permissions, networking, and storage on {node.name}.
				{/if}
			</p>
		</div>
		<div class="row g-6 tray-actions">
			<button
				type="button"
				class="btn btn-sec btn-sm"
				disabled={busy}
				onclick={() => void runDoctor()}
			>
				<Icon name="refresh" size={14} />{busy ? 'Running…' : 'Run again'}
			</button>
			<button
				type="button"
				class="btn btn-gh btn-sm btn-icon"
				aria-label="Close diagnostics for {node.name}"
				disabled={busy}
				onclick={onclose}
			>
				<Icon name="x" size={14} />
			</button>
		</div>
	</div>

	{#if busy && !result}
		<div class="stack g-8" aria-busy="true">
			<Skeleton h="34px" />
			<Skeleton h="34px" />
			<Skeleton h="34px" />
		</div>
	{:else if error}
		<ErrorNote
			{error}
			context="Couldn’t run diagnostics on {node.name}"
			onretry={() => void runDoctor()}
		/>
	{:else if result}
		<ul class="plain doc-list" aria-label="Diagnostic checks for {node.name}">
			{#each result.checks as check (check.id)}
				<li class="doc-row stack g-4">
					<div class="between-sm doc-top">
						<div class="row g-8 min-0">
							<StatusBadge look={doctorStatusLook(check.status)} dense />
							<span class="sm semi wrap-any">{check.title}</span>
						</div>
						<span class="xs mono muted">{check.id}</span>
					</div>
					<p class="xs muted wrap-any">{check.detail}</p>
					{#if check.fix}
						<p class="xs doc-fix wrap-any">{check.fix}</p>
					{/if}
				</li>
			{/each}
		</ul>
	{/if}
</div>

<style>
	.tray-head {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 12px;
		flex-wrap: wrap;
	}
	.tray-actions {
		flex: none;
	}
	.doc-list {
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		overflow: hidden;
	}
	.doc-row {
		padding: 10px 12px;
		background: var(--card);
	}
	.doc-row + .doc-row {
		border-top: 1px solid var(--border);
	}
	.doc-top {
		align-items: center;
	}
	.doc-fix {
		padding: 6px 8px;
		border-radius: var(--radius-sm);
		background: var(--muted);
		color: var(--foreground);
		font-family: var(--font-mono);
	}
</style>
