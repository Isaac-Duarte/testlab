<script lang="ts">
	// Machine page: the network condition, changed live (no restart). Anyone who can
	// use the machine; imported machines keep their own network (not shown for them).
	import { api } from '#lib/api/client.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { NetShaping } from '#lib/api/types/NetShaping.js';
	import { attempt } from '#lib/data/actions.js';
	import { networkOptionsQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import {
		choiceOf,
		conditionOf,
		netLabel,
		shapingProblem,
		unavailable,
		type NetChoice
	} from '#lib/domain/network.js';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import NetPicker from './NetPicker.svelte';

	let {
		m,
		canUse,
		revealIndex = 0
	}: { m: Machine; canUse: boolean; revealIndex?: number } = $props();
	const opts = networkOptionsQuery();
	const presets = $derived(opts.data?.presets ?? []);
	const current = $derived(m.network_condition ?? { mode: 'normal' as const });
	const isMac = $derived(m.os === 'mac_os' || m.provider === 'tart');

	let editing = $state(false);
	let choice = $state<NetChoice>('normal');
	let group = $state('');
	let shaping = $state<NetShaping>({
		delay_ms: 200,
		jitter_ms: 0,
		loss_pct: 0,
		rate_kbit: undefined
	});
	let saving = $state(false);

	function edit() {
		choice = choiceOf(current);
		group = current.group ?? '';
		shaping =
			current.mode === 'slow' && !current.preset && current.shaping
				? { ...current.shaping }
				: { delay_ms: 200, jitter_ms: 0, loss_pct: 0, rate_kbit: undefined };
		editing = true;
	}

	const wanted = $derived(conditionOf(choice, { group, shaping }));
	const blocked = $derived(
		!!unavailable(choice, opts.data) ||
			(choice === 'custom' && !!shapingProblem(shaping, opts.data))
	);
	const same = $derived(
		netLabel(wanted, presets) === netLabel(current, presets) && !m.network_error
	);

	async function save() {
		saving = true;
		const want = $state.snapshot(wanted);
		const r = await attempt(
			() => api.setNetwork(m.id, want),
			`Couldn’t change the network of ${m.name}`,
			() => void save()
		);
		saving = false;
		if (r) {
			editing = false;
			queryClient.setQueryData(keys.machine(m.id), r);
			void queryClient.invalidateQueries({ queryKey: keys.machines });
			const label = netLabel(r.network_condition, presets);
			if (r.network_error)
				toasts.error(`${m.name}: network not in effect`, r.network_error, undefined);
			else
				toasts.success(
					r.network_condition.mode === 'normal'
						? `${m.name} is back on the normal network`
						: `${m.name}: ${label}`
				);
		}
	}
</script>

<section
	class="card pad stack reveal-rise"
	style="--i:{revealIndex};gap:12px"
	aria-labelledby="net-t"
>
	<div
		style="display:flex;justify-content:space-between;align-items:baseline;gap:12px;flex-wrap:wrap"
	>
		<h2 id="net-t" class="sec-title">Network</h2>
		<LearnMore page="network" about="network conditions" />
	</div>
	<p class="sm" data-testid="net-current">
		<span style="font-weight:600">{netLabel(current, presets)}</span>
		<span class="muted">
			{#if current.mode === 'normal'}Internet through the host.
			{:else if m.state !== 'running'}Takes effect when it starts.
			{:else}In effect now.{/if}
		</span>
	</p>
	{#if m.network_error}
		<div class="note bad" role="status">
			<Icon name="warning" /><span>Not in effect: {m.network_error}</span>
		</div>
	{/if}
	{#if isMac}
		<p class="xs muted">
			Network conditions (offline, isolated, slow) aren’t supported on macOS machines.
		</p>
	{:else if canUse}
		{#if editing}
			<!-- novalidate: the bounds are checked (and said) by NetPicker; a browser's step check
			     would block 512 kbit/s silently. -->
			<form
				novalidate
				class="stack tray-in"
				style="gap:12px"
				onsubmit={(e) => {
					e.preventDefault();
					void save();
				}}
			>
				<NetPicker
					id="net-{m.id}"
					opts={opts.data}
					bind:choice
					bind:group
					bind:shaping
					label="Network condition"
				/>
				<div class="row" style="gap:8px">
					<button type="submit" class="btn btn-sec btn-sm" disabled={saving || blocked || same}>
						{saving ? 'Applying…' : 'Apply'}
					</button>
					<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = false)}>
						Cancel
					</button>
				</div>
				<span class="help">
					Applies at once, without a restart. Console and terminal keep working.
				</span>
			</form>
		{:else}
			<div class="row" style="gap:8px">
				<button type="button" class="btn btn-sec btn-sm" onclick={edit}>Change network…</button>
				{#if current.mode !== 'normal'}
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={saving}
						onclick={() => {
							choice = 'normal';
							void save();
						}}
					>
						Back to normal
					</button>
				{/if}
			</div>
		{/if}
	{/if}
</section>
