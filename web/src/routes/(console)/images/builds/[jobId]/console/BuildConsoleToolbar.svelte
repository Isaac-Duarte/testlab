<script lang="ts">
	// Dark toolbar for the image-build live screen: keeps Back to images, title/mode, and
	// Disconnect/Reconnect visible on narrow screens and collapses secondary actions into "More".
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';

	let {
		jobId,
		buildTitle,
		progressText,
		statusText,
		phase,
		live,
		fit,
		readOnly,
		buildEnded,
		fullscreen,
		onsetReadOnly,
		onctrlAltDel,
		ontoggleFit,
		ontoggleFullscreen,
		ondisconnect,
		onreconnect
	}: {
		jobId: string;
		buildTitle: string;
		progressText: string;
		statusText: string;
		phase: ConsolePhase;
		live: boolean;
		fit: boolean;
		readOnly: boolean;
		buildEnded: boolean;
		fullscreen: boolean;
		onsetReadOnly: (readOnly: boolean) => void;
		onctrlAltDel: () => void;
		ontoggleFit: () => void;
		ontoggleFullscreen: () => void;
		ondisconnect: () => void;
		onreconnect: () => void;
	} = $props();

	let confirmInput = $state(false);
	let lastJobId = $state('');

	$effect(() => {
		if (jobId !== lastJobId) {
			lastJobId = jobId;
			confirmInput = false;
		}
	});

	$effect(() => {
		if (!readOnly || buildEnded) confirmInput = false;
	});

	const logUrl = $derived(`/api/images/logs/${encodeURIComponent(jobId)}`);
	const metaText = $derived(
		buildEnded && statusText !== 'Saving image'
			? statusText
			: progressText && phase === 'connected'
				? progressText
				: progressText
					? `${statusText} · ${progressText}`
					: statusText
	);

	function enableInput() {
		confirmInput = false;
		onsetReadOnly(false);
	}

	const more: MenuItem[] = $derived([
		...(buildEnded
			? []
			: readOnly
				? [
						{
							label: 'Allow input…',
							run: () => {
								confirmInput = true;
							}
						}
					]
				: [
						{
							label: 'Switch to read-only',
							run: () => {
								confirmInput = false;
								onsetReadOnly(true);
							}
						},
						{
							label: 'Send Ctrl+Alt+Del',
							disabled: !live,
							run: onctrlAltDel
						}
					]),
		...(buildEnded
			? []
			: [
					{
						label: !fit ? 'Fit to window' : 'Actual size',
						disabled: !live,
						run: ontoggleFit
					},
					{
						label: fullscreen ? 'Leave fullscreen' : 'Fullscreen',
						run: ontoggleFullscreen
					}
				]),
		{
			label: 'Full build log',
			sep: !buildEnded,
			run: () => {
				window.open(logUrl, '_blank', 'noopener');
			}
		}
	]);
</script>

<svelte:window
	onkeydown={(e: KeyboardEvent) => {
		if (e.key === 'Escape' && confirmInput) {
			e.preventDefault();
			confirmInput = false;
		}
	}}
/>

<div role="toolbar" aria-label="Image build screen" class="bar">
	<a class="btn btn-gh btn-sm back-link" href="/images">
		<Icon name="chevronLeft" size={15} /><span class="wide">Back to images</span><span
			class="narrow sr-only"
		>
			Back to images
		</span>
	</a>
	<span aria-hidden="true" class="sep wide"></span>
	<span class="who">
		<span class="build-title">{buildTitle}</span>
		{#if !buildEnded}
			{#if readOnly}
				<span class="pill ro"><Icon name="eye" size={12} />Read-only</span>
			{:else}
				<span class="pill rw"><Icon name="keyboard" size={12} />Interactive</span>
			{/if}
		{/if}
		<span class="state num" role="status">{metaText}</span>
	</span>
	<span class="wide-flex">
		{#if !buildEnded}
			{#if !readOnly}
				<button type="button" class="btn btn-gh btn-sm" disabled={!live} onclick={onctrlAltDel}>
					<Icon name="keyboard" size={15} />Send Ctrl+Alt+Del
				</button>
				<button
					type="button"
					class="btn btn-gh btn-sm"
					onclick={() => {
						confirmInput = false;
						onsetReadOnly(true);
					}}
				>
					<Icon name="eye" size={15} />Switch to read-only
				</button>
			{:else}
				<button
					type="button"
					class="btn btn-gh btn-sm"
					aria-expanded={confirmInput}
					onclick={() => (confirmInput = !confirmInput)}
				>
					<Icon name="keyboard" size={15} />Allow input
				</button>
			{/if}
			<button type="button" class="btn btn-gh btn-sm" disabled={!live} onclick={ontoggleFit}>
				<Icon name="fit" size={15} />{!fit ? 'Fit to window' : 'Actual size'}
			</button>
			<button type="button" class="btn btn-gh btn-sm" onclick={ontoggleFullscreen}>
				<Icon name="fullscreen" size={15} />{fullscreen ? 'Leave fullscreen' : 'Fullscreen'}
			</button>
		{/if}
		<a class="btn btn-gh btn-sm" href={logUrl} target="_blank" rel="noopener">
			<Icon name="external" size={14} />Full build log<span class="sr-only">
				(opens in a new tab)
			</span>
		</a>
		{#if !buildEnded && phase !== 'failed'}<span aria-hidden="true" class="sep"></span>{/if}
	</span>
	{#if !buildEnded}
		{#if phase === 'connected' || phase === 'connecting' || phase === 'reconnecting' || phase === 'requesting'}
			<button type="button" class="btn btn-gh btn-sm" onclick={ondisconnect}>
				<Icon name="unplug" size={15} />Disconnect
			</button>
		{:else if phase === 'lost' || phase === 'closed' || phase === 'idle'}
			<button type="button" class="btn btn-sec btn-sm" onclick={onreconnect}>Reconnect</button>
		{/if}
	{/if}
	<span class="narrow-flex">
		<Menu label="More console actions" items={more} size="sm" dark />
	</span>
</div>

{#if confirmInput && readOnly && !buildEnded}
	<div class="input-confirm" role="region" aria-label="Allow keyboard and mouse input">
		<span class="confirm-copy">
			<Icon name="warning" size={15} class="warn-icon" />
			<span>
				Unattended install in progress. Accidental keys (Enter, Space, Esc) can interrupt automated
				setup.
			</span>
		</span>
		<span class="confirm-actions">
			<button type="button" class="btn btn-gh btn-sm" onclick={() => (confirmInput = false)}>
				Cancel
			</button>
			<button type="button" class="btn btn-pri btn-sm" onclick={enableInput}>Enable input</button>
		</span>
	</div>
{/if}

<style>
	.bar {
		background: var(--console-toolbar);
		border-bottom: 1px solid var(--console-border);
		padding: 6px 10px;
		display: flex;
		align-items: center;
		gap: 4px;
		position: relative;
		z-index: 20;
	}
	.bar :global(.btn-gh),
	.input-confirm :global(.btn-gh) {
		color: var(--console-foreground);
	}
	.back-link {
		padding-left: 6px;
		flex: none;
	}
	.sep {
		width: 1px;
		height: 20px;
		background: var(--console-border);
		margin: 0 6px;
		flex: none;
	}
	.who {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-weight: 600;
		margin-right: auto;
		flex: 1 1 auto;
		min-width: 0;
	}
	.build-title {
		font-size: 13.5px;
		min-width: min(96px, 100%);
		flex: 0 1 auto;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: var(--console-foreground-strong);
	}
	.state {
		font-weight: 400;
		font-size: 12.5px;
		color: var(--console-subtle);
		min-width: 0;
		flex: 0 10 auto;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.pill {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		padding: 2px 8px;
		border-radius: 999px;
		font-size: 11.5px;
		font-weight: 600;
		white-space: nowrap;
		flex: none;
	}
	.pill.ro {
		background: color-mix(in srgb, var(--os-windows) 18%, transparent);
		color: var(--os-windows);
		border: 1px solid color-mix(in srgb, var(--os-windows) 35%, transparent);
	}
	.pill.rw {
		background: var(--status-busy-soft);
		color: var(--status-busy-text);
		border: 1px solid color-mix(in srgb, var(--console-status-busy) 40%, transparent);
	}
	.wide-flex {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		flex: none;
	}
	.narrow-flex,
	.narrow {
		display: none;
	}
	.input-confirm {
		background: var(--console-surface);
		border-bottom: 1px solid var(--console-border);
		padding: 10px 14px;
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 12px;
		flex-wrap: wrap;
		position: relative;
		z-index: 19;
	}
	.confirm-copy {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-size: 13px;
		color: var(--console-foreground);
		min-width: 0;
		flex: 1 1 260px;
	}
	.confirm-copy :global(.warn-icon) {
		color: var(--console-status-busy);
		flex: none;
	}
	.confirm-actions {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		flex: none;
		margin-left: auto;
	}
	@media (max-width: 1080px) {
		.wide,
		.wide-flex {
			display: none;
		}
		.narrow-flex {
			display: inline-flex;
		}
		.narrow {
			display: inline;
		}
	}
</style>
