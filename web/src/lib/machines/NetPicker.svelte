<script lang="ts">
	// WP-15: pick a network condition: normal, offline, isolated (with a group), a slow
	// preset, or custom slow values. Used by the wizard and the machine page.
	import type { NetShaping } from '#lib/api/types/NetShaping.js';
	import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';
	import { NET_HELP, shapingProblem, unavailable, type NetChoice } from '#lib/domain/network.js';

	let {
		id,
		opts,
		choice = $bindable(),
		group = $bindable(),
		shaping = $bindable(),
		label = 'Network'
	}: {
		id: string;
		opts: NetworkOptions | undefined;
		choice: NetChoice;
		group: string;
		shaping: NetShaping;
		label?: string;
	} = $props();

	const preset = $derived(
		choice.startsWith('preset:')
			? opts?.presets.find((p) => `preset:${p.id}` === choice)
			: undefined
	);
	const why = $derived(unavailable(choice, opts));
	const problem = $derived(choice === 'custom' ? shapingProblem(shaping, opts) : '');
	const help = $derived(
		why ??
			(preset
				? `${preset.summary}. ${NET_HELP.slow}`
				: choice === 'custom'
					? problem ||
						'Latency and loss apply to traffic to the machine (the round trip sees all of it); the cap applies both ways.'
					: NET_HELP[choice as 'normal' | 'offline' | 'isolated'])
	);
	const slowWhy = $derived(opts && !opts.slow.available ? ' (not available here)' : '');
	const capOn = $derived(shaping.rate_kbit !== null && shaping.rate_kbit !== undefined);
</script>

<div class="stack" style="gap:10px">
	<div class="field">
		<label class="label" for="{id}-mode">{label}</label>
		<select
			id="{id}-mode"
			class="input"
			bind:value={choice}
			aria-describedby="{id}-help"
			aria-invalid={!!why || !!problem || undefined}
		>
			<option value="normal">Normal</option>
			<option value="offline" disabled={!!unavailable('offline', opts)}>Offline</option>
			<option value="isolated" disabled={!!unavailable('isolated', opts)}>Isolated</option>
			<optgroup label="Slow network{slowWhy}">
				{#each opts?.presets ?? [] as p (p.id)}
					<option value="preset:{p.id}" disabled={!opts?.slow.available}>
						{p.label} ({p.summary})
					</option>
				{/each}
				<option value="custom" disabled={!opts?.slow.available}>Custom…</option>
			</optgroup>
		</select>
		<span id="{id}-help" class="help {why || problem ? 'err' : ''}">{help}</span>
	</div>
	{#if choice === 'isolated'}
		<div class="field">
			<label class="label" for="{id}-group">Group <span class="opt">(optional)</span></label>
			<input
				id="{id}-group"
				class="input mono"
				maxlength={opts?.limits.max_group_len ?? 32}
				bind:value={group}
				placeholder="e.g. lab1"
				autocomplete="off"
				spellcheck="false"
				aria-describedby="{id}-group-help"
			/>
			<span id="{id}-group-help" class="help">
				Machines with the same group reach each other, whoever owns them. Empty: your other isolated
				machines without a group.
			</span>
		</div>
	{:else if choice === 'custom'}
		<div class="custom">
			<div class="field">
				<label class="label" for="{id}-delay">Latency (ms)</label><input
					id="{id}-delay"
					class="input num"
					type="number"
					min="0"
					max={opts?.limits.max_delay_ms}
					step="10"
					bind:value={shaping.delay_ms}
				/>
			</div>
			<div class="field">
				<label class="label" for="{id}-jitter">Jitter (ms)</label><input
					id="{id}-jitter"
					class="input num"
					type="number"
					min="0"
					max={opts?.limits.max_jitter_ms}
					step="5"
					bind:value={shaping.jitter_ms}
				/>
			</div>
			<div class="field">
				<label class="label" for="{id}-loss">Loss (%)</label><input
					id="{id}-loss"
					class="input num"
					type="number"
					min="0"
					max={opts?.limits.max_loss_pct}
					step="0.5"
					bind:value={shaping.loss_pct}
				/>
			</div>
			<div class="field">
				<label class="label" for="{id}-rate">Bandwidth (kbit/s)</label>
				<input
					id="{id}-rate"
					class="input num"
					type="number"
					min={opts?.limits.min_rate_kbit}
					max={opts?.limits.max_rate_kbit}
					step="100"
					placeholder="No cap"
					value={capOn ? shaping.rate_kbit : ''}
					oninput={(e) => {
						const v = e.currentTarget.value;
						shaping.rate_kbit = v === '' ? undefined : Number(v);
					}}
				/>
			</div>
		</div>
	{/if}
</div>

<style>
	.custom {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(130px, 1fr));
		gap: 12px;
	}
</style>
