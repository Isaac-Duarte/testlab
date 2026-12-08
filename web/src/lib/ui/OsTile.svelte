<script lang="ts">
	// OS picker tile: a radio item rendered as a card (inside a Bits UI RadioGroup.Root).
	// Unavailable tiles stay visible, dimmed, and say why.
	import { RadioGroup } from 'bits-ui';
	import type { OsChoice } from '#lib/domain/catalog.js';
	import OsIcon from './OsIcon.svelte';

	let { choice }: { choice: OsChoice } = $props();
</script>

<RadioGroup.Item value={choice.id} disabled={!!choice.unavailable} class="tile {choice.unavailable ? 'off' : ''}" aria-describedby="os-note-{choice.id}">
	<span style="display:flex;justify-content:space-between;align-items:flex-start;width:100%;{choice.unavailable ? 'opacity:0.7' : ''}">
		<OsIcon kind={choice.kind} />
		<span class="radio"><span></span></span>
	</span>
	<span class="stack" style="gap:2px">
		<span style="font-weight:600;font-size:15px">{choice.name}</span>
		<span style="font-size:12.5px;color:var(--muted-foreground)">{choice.desc}</span>
	</span>
	<span id="os-note-{choice.id}" class="xs" style="font-weight:500;color:{choice.unavailable ? 'var(--status-error-text)' : 'var(--muted-foreground)'}">
		{choice.unavailable ?? (choice.minutes <= 1 ? 'Ready in under a minute' : `Ready in about ${choice.minutes} min`)}
	</span>
</RadioGroup.Item>
