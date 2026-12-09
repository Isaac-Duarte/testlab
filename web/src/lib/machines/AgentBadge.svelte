<script lang="ts">
	// The agent's state as a badge: shape + colour + words (never colour alone).
	import type { AgentState } from '#lib/api/types/AgentState.js';
	import { agentLook } from '#lib/domain/agent.js';

	let { state, version = null }: { state: AgentState; version?: string | null } = $props();
	const look = $derived(agentLook(state));
</script>

<span class="badge {look.cls}">
	{#if look.shape === 'ring'}<svg
			class="spin"
			width="10"
			height="10"
			viewBox="0 0 10 10"
			aria-hidden="true"
		>
			<circle
				cx="5"
				cy="5"
				r="3.6"
				fill="none"
				stroke="currentColor"
				stroke-width="1.8"
				stroke-dasharray="15 8"
			/>
		</svg>
	{:else if look.shape === 'circle'}<svg
			width="10"
			height="10"
			viewBox="0 0 10 10"
			aria-hidden="true"
		>
			<circle cx="5" cy="5" r="4" fill="currentColor" />
		</svg>
	{:else if look.shape === 'triangle'}<svg
			width="10"
			height="10"
			viewBox="0 0 10 10"
			aria-hidden="true"
		>
			<path d="M5 0.6L9.6 9H0.4Z" fill="currentColor" />
		</svg>
	{:else}<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
			<rect x="1.5" y="1.5" width="7" height="7" rx="1.5" fill="currentColor" />
		</svg>{/if}
	{look.label}{#if state === 'installed' && version}, {version}{/if}
</span>
