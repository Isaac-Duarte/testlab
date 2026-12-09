<script lang="ts">
	// Where Testlab keeps its files (WP-18): one row per location with its folder, free space,
	// the disk under it, and plain words when it can't be used (e.g. the USB drive is out).
	import type { StorageLocation } from '#lib/api/types/StorageLocation.js';
	import { diskSize } from '#lib/domain/format.js';
	import {
		diskTags,
		sharedWith,
		sortStorage,
		STORAGE_HELP,
		STORAGE_LABELS,
		storageLevel,
		storageUse,
		storageWarnings,
		unavailableText
	} from '#lib/domain/storage.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';

	let { storage }: { storage: StorageLocation[] } = $props();
	const rows = $derived(sortStorage(storage));
	const lvl = (l: 'ok' | 'warn' | 'err') => (l === 'ok' ? 'used' : l);
</script>

<div class="stack" style="gap:10px">
	<div>
		<h3 class="sub">Storage</h3>
		<p class="sm muted" style="margin-top:2px">
			Machine disks, installer files and the archive. Move them with <span class="mono">
				labctl migrate-storage
			</span>.
		</p>
	</div>
	{#if rows.length === 0}
		<p class="sm muted">This version of labd doesn’t report its storage locations.</p>
	{:else}
		<ul class="locs" aria-label="Storage locations">
			{#each rows as loc (loc.kind)}
				{@const use = storageUse(loc)}
				{@const tags = diskTags(loc)}
				{@const warnings = storageWarnings(loc)}
				{@const same = sharedWith(loc)}
				<li class="loc {loc.available ? '' : 'off'}">
					<div class="head">
						<span class="ico" aria-hidden="true">
							<Icon name={loc.kind === 'archive' ? 'archive' : 'drive'} size={18} />
						</span>
						<div class="stack what" style="gap:2px;min-width:0">
							<div class="row" style="gap:8px">
								<span style="font-weight:600">{STORAGE_LABELS[loc.kind]}</span>
								{#if !loc.available}<span class="badge s-err" style="height:22px">
										<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
											<path d="M5 0.6L9.6 9H0.4Z" fill="currentColor" />
										</svg>Not available
									</span>{/if}
								{#each tags as t (t)}<span
										class="chip {t === 'spinning disk' || t === 'USB'
											? loc.kind === 'data'
												? 'warn'
												: ''
											: ''}"
									>
										{t}
									</span>{/each}
								{#if loc.device}<span class="chip mono">{loc.device}</span>{/if}
							</div>
							<span class="mono xs" style="overflow-wrap:anywhere">{loc.path}</span>
							<span class="xs muted">
								{STORAGE_HELP[loc.kind]}{same ? ` ${same}` : ''}{loc.required_mount
									? ` Must be on the drive mounted at ${loc.required_mount}.`
									: ''}
							</span>
						</div>
						{#if use}<span class="sm num nowrap free">
								{diskSize(use.free)} free of {diskSize(use.total)}
							</span>{/if}
					</div>
					{#if use}
						<Meter
							size="mid"
							label="{STORAGE_LABELS[loc.kind]}: space used"
							total={use.total}
							valueText="{diskSize(use.used)} of {diskSize(use.total)} used, {diskSize(
								use.free
							)} free"
							segments={[{ value: use.used, kind: lvl(storageLevel(use.frac)) }]}
						/>
					{/if}
					{#if !loc.available}
						<div class="note bad" role="note">
							<Icon name="warning" />
							<span>
								<strong>{unavailableText(loc).reason}</strong>
								{unavailableText(loc).hint}
							</span>
						</div>
					{/if}
					{#each warnings as w (w)}
						<div class="note warn" role="note"><Icon name="warning" /><span>{w}</span></div>
					{/each}
				</li>
			{/each}
		</ul>
	{/if}
</div>

<style>
	.sub {
		font-size: 15px;
		font-weight: 600;
		font-family: var(--font-sans);
		letter-spacing: 0;
	}
	.locs {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		border: 1px solid var(--border);
		border-radius: 10px;
	}
	.loc {
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding: 14px 16px;
	}
	.loc + .loc {
		border-top: 1px solid var(--border);
	}
	.loc.off {
		background: color-mix(in srgb, var(--status-error-soft) 35%, transparent);
	}
	.head {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 12px;
		align-items: center;
	}
	/* On phones the free space wraps under the text (right-aligned) instead of squeezing it. */
	.what {
		flex: 1 1 200px;
	}
	.free {
		align-self: flex-start;
		margin-left: auto;
	}
	.ico {
		display: grid;
		place-items: center;
		width: 34px;
		height: 34px;
		flex: none;
		border-radius: 8px;
		background: var(--muted);
		color: var(--muted-foreground);
		align-self: flex-start;
	}
</style>
