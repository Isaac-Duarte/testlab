<script lang="ts">
	// Size preset card: what it is, and what it would cost from the shared host, before anyone
	// clicks. A preset that doesn't fit stays visible, disabled, with the reason.
	import { RadioGroup } from 'bits-ui';
	import type { Cost } from '#lib/domain/capacity.js';
	import { gb } from '#lib/domain/format.js';
	import Meter from './Meter.svelte';

	let { value, name, blurb, cost, recommended = false }: { value: string; name: string; blurb: string; cost: Cost; recommended?: boolean } = $props();

	const r = $derived(cost.resources);
	const tag = $derived(cost.tag || (recommended ? 'Recommended' : ''));
</script>

<RadioGroup.Item {value} disabled={!cost.fits} class="tile" aria-describedby="size-cost-{value}" style="gap:12px">
	<span style="display:flex;justify-content:space-between;align-items:center;width:100%;gap:8px">
		<span style="font-weight:600;font-size:16px">{name}</span>
		{#if tag}
			<span class="xs" style="font-weight:600;padding:2px 8px;border-radius:9999px;background:{cost.fits ? 'var(--accent)' : 'var(--status-error-soft)'};color:{cost.fits ? 'var(--accent-foreground)' : 'var(--status-error-text)'}">{tag}</span>
		{/if}
	</span>
	<span class="num" style="font-family:var(--font-display);font-size:26px;font-weight:600;letter-spacing:-0.02em;line-height:1"
		>{gb(r.memory_mib).replace(' GB', '')}<span style="font-size:14px;font-family:var(--font-sans);font-weight:500;color:var(--muted-foreground)"> GB RAM</span></span
	>
	<span class="sm muted">{r.vcpus} vCPU, disk up to {r.disk_gib} GB. {blurb}</span>
	<span class="stack" style="gap:6px;width:100%">
		{#if cost.host.known}
			<Meter
				size="mid"
				label="Host RAM if you pick {name}"
				total={cost.host.poolMib}
				valueText="{gb(cost.host.usedMib)} in use, this adds {gb(cost.host.addMib)}"
				segments={[
					{ value: cost.host.usedMib, kind: 'used' },
					{ value: cost.host.addMib, kind: cost.fits ? 'add' : 'err' }
				]}
			/>
		{/if}
		<span id="size-cost-{value}" style="font-size:12.5px;color:{cost.fits ? 'var(--muted-foreground)' : 'var(--status-error-text)'}">{cost.line}</span>
	</span>
</RadioGroup.Item>
