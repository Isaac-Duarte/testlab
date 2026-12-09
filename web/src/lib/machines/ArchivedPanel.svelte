<script lang="ts">
	// An archived machine's page: when and where it was archived, how big the copy is, the
	// snapshots it had, and the way back (Restore) or out (Delete).
	import type { Machine } from '#lib/api/types/Machine.js';
	import { capacityQuery, getSession } from '#lib/data/queries.svelte.js';
	import { osLabel } from '#lib/domain/catalog.js';
	import { ago, dateTime, diskSize, firstName, sizeFull, utcTitle } from '#lib/domain/format.js';
	import { archiveLocation, unavailableText } from '#lib/domain/storage.js';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		m,
		canManage,
		busy = false,
		onrestore,
		ondelete
	}: {
		m: Machine;
		canManage: boolean;
		busy?: boolean;
		onrestore: () => void;
		ondelete: () => void;
	} = $props();

	const session = getSession();
	const cap = capacityQuery();
	const where = $derived(archiveLocation(cap.data?.storage));
	const owner = $derived(session.nameOf(m.owner_id, m.owner_login));
	const a = $derived(m.archive);
</script>

<div class="split">
	<section class="card pad grow stack" style="gap:16px" aria-labelledby="arch-t">
		<div style="display:flex;gap:12px;align-items:flex-start">
			<span class="arch-ico" aria-hidden="true"><Icon name="archive" size={22} /></span>
			<div class="stack" style="gap:4px">
				<h2 id="arch-t" class="sec-title">This machine is archived</h2>
				<p class="sm muted">
					Stored compressed on the archive drive. Uses no RAM and doesn’t count toward {m.owner_id ===
					session.me.id
						? 'your'
						: `${firstName(owner)}’s`} disk quota. Restore it to use it.
				</p>
			</div>
		</div>

		{#if a}
			<dl class="kv">
				<div>
					<dt>Archived</dt>
					<dd title={utcTitle(a.archived_at)}>{dateTime(a.archived_at)} ({ago(a.archived_at)})</dd>
				</div>
				{#if session.isAdmin}<div>
						<dt>Where</dt>
						<dd class="mono" style="overflow-wrap:anywhere">{a.path}</dd>
					</div>{/if}
				<div>
					<dt>Size of the copy</dt>
					<dd>
						{diskSize(a.size_bytes)}
						<span class="muted">(compressed; up to {m.resources.disk_gib} GB once restored)</span>
					</dd>
				</div>
				<div>
					<dt>Snapshots it had</dt>
					<dd>
						{#if a.snapshots.length}
							<span class="row" style="gap:6px">
								{#each a.snapshots as s (s)}<span class="chip mono">{s}</span>{/each}
							</span>
							<span class="xs muted" style="display:block;margin-top:6px">
								Folded into the archived disk. Names kept for reference.
							</span>
						{:else}
							<span class="muted">None</span>
						{/if}
					</dd>
				</div>
			</dl>
		{:else}
			<p class="sm muted">Archive location unknown. Ask an admin.</p>
		{/if}

		{#if where && !where.available}
			<div class="note warn" role="status">
				<Icon name="warning" />
				<span><strong>{unavailableText(where).reason}</strong> {unavailableText(where).hint}</span>
			</div>
		{/if}

		{#if canManage}
			<div class="row" style="gap:8px">
				<button type="button" class="btn btn-pri" disabled={busy} onclick={onrestore}>
					<Icon name="undo" />Restore…
				</button>
				<button type="button" class="btn btn-red outlined" disabled={busy} onclick={ondelete}>
					<Icon name="trash" />Delete…
				</button>
			</div>
		{:else}
			<p class="sm muted">
				Only {firstName(owner)} (the owner) and admins can restore or delete it.
			</p>
		{/if}
	</section>

	<section class="card pad side-col stack" style="gap:2px" aria-labelledby="arch-det-t">
		<h2 id="arch-det-t" class="sec-title" style="margin-bottom:8px">Details</h2>
		<dl class="kv">
			<div>
				<dt>System</dt>
				<dd>{osLabel(m)}</dd>
			</div>
			<div>
				<dt>Size</dt>
				<dd>{sizeFull(m.resources)}</dd>
			</div>
			<div>
				<dt>Owner</dt>
				<dd>{owner}{m.owner_id === session.me.id ? ' (you)' : ''}</dd>
			</div>
			<div>
				<dt>Created</dt>
				<dd title={utcTitle(m.created_at)}>{dateTime(m.created_at)}</dd>
			</div>
		</dl>
	</section>
</div>

<style>
	.arch-ico {
		display: grid;
		place-items: center;
		width: 40px;
		height: 40px;
		flex: none;
		border-radius: 10px;
		background: var(--muted);
		color: var(--muted-foreground);
	}
	.kv {
		margin: 0;
	}
	.kv > div {
		display: flex;
		justify-content: space-between;
		gap: 16px;
		padding: 9px 0;
		font-size: 13px;
	}
	.kv > div + div {
		border-top: 1px solid var(--border);
	}
	.kv dt {
		color: var(--muted-foreground);
		white-space: nowrap;
	}
	.kv dd {
		margin: 0;
		text-align: right;
		min-width: 0;
	}
	.kv .row {
		justify-content: flex-end;
	}
</style>
