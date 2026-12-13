<script lang="ts">
	// Expandable recent delivery attempts log for a single webhook endpoint.
	import { webhookDeliveriesQuery } from '#lib/data/queries.svelte.js';
	import { auditTime, utcTitle } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	let {
		webhookId,
		webhookName
	}: {
		webhookId: string;
		webhookName: string;
	} = $props();

	const deliveries = webhookDeliveriesQuery(() => webhookId);
</script>

<div
	class="deliv-tray divider-top stack g-8 tray-in"
	role="region"
	aria-label="Recent deliveries for {webhookName}"
>
	<div class="between-sm" style="align-items:center">
		<span class="xs semi muted">Recent deliveries</span>
		<button
			type="button"
			class="btn btn-gh btn-sm"
			disabled={deliveries.isFetching}
			onclick={() => void deliveries.refetch()}
		>
			<Icon name="refresh" size={13} />Refresh
		</button>
	</div>

	{#if deliveries.isPending}
		<div class="stack g-6" aria-busy="true">
			<Skeleton h="30px" />
			<Skeleton h="30px" />
		</div>
	{:else if deliveries.isError}
		<ErrorNote
			error={deliveries.error}
			context="Couldn’t load delivery history"
			onretry={() => deliveries.refetch()}
		/>
	{:else if !deliveries.data || deliveries.data.length === 0}
		<p class="xs muted">No deliveries recorded yet. Send a test event to verify this endpoint.</p>
	{:else}
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div
			class="scroll deliv-scroll"
			tabindex="0"
			role="region"
			aria-label="Delivery attempts table for {webhookName}"
		>
			<div role="table" aria-label="Delivery attempts" style="min-width:520px">
				<div role="row" class="trow head deliv-cols">
					<span role="columnheader">Outcome</span>
					<span role="columnheader">Event</span>
					<span role="columnheader">Latency</span>
					<span role="columnheader">Time</span>
					<span role="columnheader">Detail</span>
				</div>
				{#each deliveries.data as d (d.id)}
					<div role="row" class="trow deliv-cols">
						<div role="cell">
							<span class="chip {d.ok ? 'ok' : 'err-chip'} num">
								<StatusShape shape={d.ok ? 'circle' : 'square'} size={8} />
								{d.status_code !== undefined ? `HTTP ${d.status_code}` : d.ok ? 'OK' : 'Error'}
							</span>
						</div>
						<div role="cell" class="mono xs">{d.event}</div>
						<div role="cell" class="num xs muted">{d.duration_ms} ms</div>
						<div role="cell" class="xs muted" title={utcTitle(d.created_at)}>
							{auditTime(d.created_at)}
						</div>
						<div role="cell" class="xs muted wrap-any">
							{d.error ?? (d.ok ? 'Delivered' : 'Failed')}
						</div>
					</div>
				{/each}
			</div>
		</div>
	{/if}
</div>

<style>
	.deliv-scroll {
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
	}
	.deliv-cols {
		grid-template-columns: 108px 135px 80px 140px minmax(120px, 1fr);
	}
	.err-chip {
		background: var(--status-error-soft);
		color: var(--status-error-text);
	}
</style>
