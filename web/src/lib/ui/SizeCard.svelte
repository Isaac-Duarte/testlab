<script lang="ts">
	// Size preset card: what it is, and what it would cost from the shared host, before anyone
	// clicks. A size that doesn't fit stays visible, disabled, with the reason and a way out.
	import { RadioGroup } from 'bits-ui';
	import type { Cost } from '#lib/domain/capacity.js';
	import { gb } from '#lib/domain/format.js';
	import Meter from './Meter.svelte';

	let {
		value,
		name,
		blurb,
		cost,
		recommended = false
	}: { value: string; name: string; blurb: string; cost: Cost; recommended?: boolean } = $props();

	const r = $derived(cost.resources);
	const tag = $derived(cost.tag || (recommended ? 'Recommended' : ''));
	const hostBlockedOnly = $derived(!cost.host.fits && cost.quota.fits);
	const recoveryHref = $derived(hostBlockedOnly ? '/?view=team' : '/');
	const recoveryLabel = $derived(
		hostBlockedOnly ? 'Show team machines' : 'Show my running machines'
	);
</script>

{#snippet body()}
	<span style="display:flex;justify-content:space-between;align-items:center;width:100%;gap:8px">
		<span style="font-weight:600;font-size:16px">{name}</span>
		{#if tag}
			<span
				class="xs"
				style="font-weight:600;padding:2px 8px;border-radius:9999px;background:{cost.fits
					? 'var(--accent)'
					: 'var(--status-error-soft)'};color:{cost.fits
					? 'var(--accent-foreground)'
					: 'var(--status-error-text)'}"
			>
				{tag}
			</span>
		{/if}
	</span>
	<span
		class="num"
		style="font-family:var(--font-display);font-size:26px;font-weight:600;letter-spacing:-0.02em;line-height:1;{cost.fits
			? ''
			: 'opacity:0.7'}"
	>
		{gb(r.memory_mib).replace(/ [GM]B$/, '')}<span
			style="font-size:14px;font-family:var(--font-sans);font-weight:500;color:var(--muted-foreground)"
		>
			&nbsp;{gb(r.memory_mib).endsWith('MB') ? 'MB' : 'GB'} RAM
		</span>
	</span>
	<span class="sm muted">{r.vcpus} vCPU, disk up to {r.disk_gib} GB. {blurb}</span>
	<span class="stack" style="gap:6px;width:100%">
		{#if cost.host.known}
			<Meter
				size="mid"
				decorative
				label="Host RAM if you pick {name}"
				total={cost.host.poolMib}
				valueText="{gb(cost.host.usedMib)} in use, this adds {gb(cost.host.addMib)}"
				segments={[
					{ value: cost.host.usedMib, kind: 'used' },
					{ value: cost.host.addMib, kind: cost.fits ? 'add' : 'err', striped: true }
				]}
			/>
		{/if}
		<span
			id="size-cost-{value}"
			style="font-size:12.5px;color:{cost.fits
				? 'var(--muted-foreground)'
				: 'var(--status-error-text)'}"
		>
			{cost.line}
		</span>
	</span>
{/snippet}

{#if cost.fits}
	<RadioGroup.Item {value} class="tile" aria-describedby="size-cost-{value}" style="gap:12px">
		{@render body()}
	</RadioGroup.Item>
{:else}
	<div class="tile off size-off">
		<div
			class="size-off-radio"
			role="radio"
			aria-checked="false"
			aria-disabled="true"
			aria-describedby="size-cost-{value}"
		>
			{@render body()}
		</div>
		<a class="btn btn-sec btn-sm" href={recoveryHref} style="align-self:flex-start">
			{recoveryLabel}
		</a>
	</div>
{/if}

<style>
	.size-off {
		gap: 12px;
	}
	.size-off-radio {
		display: flex;
		flex-direction: column;
		gap: 12px;
		width: 100%;
	}
</style>
