<script lang="ts">
	// The agent's state as a badge: shape + colour + words (never colour alone).
	import type { AgentState } from '#lib/api/types/AgentState.js';
	import { agentLook } from '#lib/domain/agent.js';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	let { state, version = null }: { state: AgentState; version?: string | null } = $props();
	const look = $derived(agentLook(state));
</script>

<span class="badge {look.cls}">
	<StatusShape shape={look.shape} />
	{look.label}{#if state === 'installed' && version}, {version}{/if}
</span>
