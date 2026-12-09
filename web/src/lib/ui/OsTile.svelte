<script lang="ts">
	// OS picker tile: a radio item rendered as a card (inside a Bits UI RadioGroup.Root).
	// Unavailable tiles stay visible, dimmed, and say why (labd's plain-English reason). For
	// admins, `fix` adds a link to the Images screen under the tile (a link can't sit inside
	// the radio itself).
	import { RadioGroup } from 'bits-ui';
	import { readyIn, type OsChoice } from '#lib/domain/catalog.js';
	import Icon from './Icon.svelte';
	import OsIcon from './OsIcon.svelte';

	let { choice, fix }: { choice: OsChoice; fix?: string } = $props();
</script>

<div class="stack" style="gap:6px">
	<RadioGroup.Item
		value={choice.id}
		disabled={!!choice.unavailable}
		class="tile {choice.unavailable ? 'off' : ''}"
		aria-describedby="os-note-{choice.id}"
		style="flex:1"
	>
		<span
			style="display:flex;justify-content:space-between;align-items:flex-start;width:100%;{choice.unavailable
				? 'opacity:0.7'
				: ''}"
		>
			<OsIcon kind={choice.kind} />
			<span class="radio"><span></span></span>
		</span>
		<span class="stack" style="gap:2px">
			<span style="font-weight:600;font-size:15px">{choice.name}</span>
			<span style="font-size:12.5px;color:var(--muted-foreground)">{choice.desc}</span>
		</span>
		<span
			id="os-note-{choice.id}"
			class="xs"
			style="font-weight:500;color:{choice.unavailable
				? 'var(--status-error-text)'
				: 'var(--muted-foreground)'}"
		>
			{choice.unavailable ?? readyIn(choice.minutes)}
		</span>
	</RadioGroup.Item>
	{#if fix}
		<a
			class="xs"
			href="/images#setup-{choice.id}"
			style="display:inline-flex;gap:4px;align-items:center;padding-left:4px"
		>
			<Icon name="chevronRight" size={12} />{fix}
		</a>
	{/if}
</div>
