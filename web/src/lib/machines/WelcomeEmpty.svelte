<script lang="ts">
	// First day: say what a machine is, show the three steps, offer one main action. Right
	// after install nothing can be created yet: admins are sent to Images to prepare a base
	// image first, members are told an admin has to.
	import { catalogQuery, getSession } from '#lib/data/queries.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';

	let { name, teamCount, onteam }: { name: string; teamCount: number; onteam: () => void } =
		$props();
	const session = getSession();
	const cat = catalogQuery();
	// Unknown while loading: assume machines can be created (the usual case).
	const nothingYet = $derived(!!cat.data && !cat.data.os.some((o) => o.available));
	const quickest = $derived(
		cat.data?.os.filter((o) => o.available).sort((a, b) => a.minutes - b.minutes)[0]
	);
</script>

<section class="card welcome-card" aria-labelledby="welcome-t">
	<div class="stack welcome-copy" style="gap:18px">
		<span
			class="chip accent"
			style="align-self:flex-start;height:auto;min-height:22px;white-space:normal;padding:3px 10px"
		>
			Welcome, {name}
		</span>
		<h2 id="welcome-t" style="font-size:var(--text-3xl);line-height:40px">No machines yet</h2>
		<p style="font-size:16px;line-height:24px;color:var(--muted-foreground);max-width:460px">
			A machine is a disposable VM on the shared host. Creating one takes {quickest &&
			quickest.minutes <= 1
				? 'under a minute'
				: 'a few minutes'}.
		</p>
		{#if nothingYet}
			<div class="note info" role="note" style="max-width:520px">
				<Icon name="info" />
				<span>
					{#if session.isAdmin}
						<b style="font-weight:600">No base image yet.</b> Every machine is a copy of one. On Images,
						download Ubuntu Server (a few minutes) or build Windows 11 (about 15 minutes).
					{:else}
						<b style="font-weight:600">No base image yet.</b> An admin needs to prepare one before machines
						can be created.
					{/if}
				</span>
			</div>
		{/if}
		<ol class="plain stack" style="gap:12px">
			{#each ['Pick an operating system', 'Pick a size', 'Open its desktop in the browser'] as step, i (step)}
				<li style="display:flex;gap:12px;align-items:center">
					<span class="avatar" style="width:28px;height:28px;font-size:13px" aria-hidden="true">
						{i + 1}
					</span>{step}
				</li>
			{/each}
		</ol>
		<div class="row" style="padding-top:4px">
			{#if nothingYet && session.isAdmin}
				<a class="btn btn-pri btn-lg" href="/images">Set up a base image</a>
			{:else if !nothingYet}
				<a class="btn btn-pri btn-lg" href="/machines/new" data-tour="new-machine">
					Create your first machine
				</a>
			{/if}
			<a class="btn btn-gh btn-lg" href="/help">How machines work</a>
		</div>
		{#if teamCount > 0}
			<p class="sm muted">
				{teamCount === 1 ? '1 machine' : `${teamCount} machines`} on the host belong to others. See them
				under
				<button type="button" class="link-btn" onclick={onteam}>Team</button>.
			</p>
		{/if}
	</div>

	<div class="vm-stage" aria-hidden="true">
		<div class="vm-grid"></div>
		<span class="vm-tick tl"></span>
		<span class="vm-tick tr"></span>
		<span class="vm-tick bl"></span>
		<span class="vm-tick br"></span>

		<div class="vm-monitor">
			<div class="vm-screen">
				<div class="vm-screen-grid"></div>
				<div class="vm-horizon"></div>
				<div class="vm-scan"></div>

				<div class="vm-os-win">
					<div class="vm-win-bar">
						<span class="vm-dot"></span>
						<span class="vm-dot"></span>
						<span class="vm-dot"></span>
						<span class="vm-win-title"></span>
					</div>
					<div class="vm-win-body">
						<div class="vm-win-side">
							<span></span>
							<span></span>
							<span></span>
						</div>
						<div class="vm-win-main">
							<span class="b1"></span>
							<span class="b2"></span>
							<span class="b3"></span>
						</div>
					</div>
				</div>

				<div class="vm-term">
					<div class="vm-term-bar">
						<span class="vm-term-dot"></span>
						<span class="vm-term-dot"></span>
						<span class="vm-term-led"></span>
					</div>
					<div class="vm-term-lines">
						<span class="tl tl-cmd"></span>
						<span class="tl tl-out1"></span>
						<span class="tl tl-out2"></span>
						<span class="tl-prompt">
							<span class="tl tl-in"></span>
							<span class="vm-cursor"></span>
						</span>
					</div>
				</div>

				<div class="vm-dock">
					<span class="vm-dock-pill"></span>
					<span class="vm-dock-dot"></span>
				</div>
			</div>
			<div class="vm-stand"></div>
		</div>
	</div>
</section>

<style>
	.welcome-card {
		padding: 40px clamp(20px, 5vw, 56px);
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(300px, 100%), 1fr));
		gap: 40px;
		align-items: center;
	}
	.welcome-copy {
		min-width: 0;
		animation: welcome-enter 300ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) backwards;
	}
	.vm-stage {
		position: relative;
		aspect-ratio: 4 / 3;
		border-radius: 14px;
		background: var(--muted);
		border: 1px solid var(--border);
		overflow: hidden;
		pointer-events: none;
		animation: welcome-enter 340ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) 70ms backwards;
	}
	.vm-grid {
		position: absolute;
		inset: 0;
		background-image:
			linear-gradient(
				to right,
				color-mix(in srgb, var(--foreground) 6%, transparent) 1px,
				transparent 1px
			),
			linear-gradient(
				to bottom,
				color-mix(in srgb, var(--foreground) 6%, transparent) 1px,
				transparent 1px
			);
		background-size: 20px 20px;
		mask-image: radial-gradient(ellipse 85% 85% at 50% 50%, #000 45%, transparent 100%);
	}
	.vm-tick {
		position: absolute;
		width: 8px;
		height: 8px;
		border-color: color-mix(in srgb, var(--foreground) 24%, transparent);
		border-style: solid;
		border-width: 0;
	}
	.vm-tick.tl {
		top: 10px;
		left: 10px;
		border-top-width: 1.5px;
		border-left-width: 1.5px;
	}
	.vm-tick.tr {
		top: 10px;
		right: 10px;
		border-top-width: 1.5px;
		border-right-width: 1.5px;
	}
	.vm-tick.bl {
		bottom: 10px;
		left: 10px;
		border-bottom-width: 1.5px;
		border-left-width: 1.5px;
	}
	.vm-tick.br {
		bottom: 10px;
		right: 10px;
		border-bottom-width: 1.5px;
		border-right-width: 1.5px;
	}
	.vm-monitor {
		position: absolute;
		left: 9%;
		top: 11%;
		width: 82%;
		height: 78%;
	}
	.vm-screen {
		position: absolute;
		inset: 0 0 14% 0;
		border-radius: 13px;
		border: 3px solid var(--foreground);
		background: var(--card);
		overflow: hidden;
		box-shadow: var(--shadow-md);
	}
	.vm-screen-grid {
		position: absolute;
		inset: 0;
		background-image: radial-gradient(
			circle,
			color-mix(in srgb, var(--foreground) 12%, transparent) 1px,
			transparent 1px
		);
		background-size: 14px 14px;
		opacity: 0.6;
	}
	.vm-horizon {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		height: 34%;
		background: color-mix(in srgb, var(--primary) 10%, var(--card));
		border-top: 1px solid color-mix(in srgb, var(--foreground) 10%, transparent);
	}
	.vm-scan {
		position: absolute;
		left: 0;
		right: 0;
		top: -36%;
		height: 36%;
		background: linear-gradient(
			180deg,
			transparent 0%,
			color-mix(in srgb, var(--foreground) 7%, transparent) 50%,
			transparent 100%
		);
		animation: vm-scan 6.8s ease-in-out infinite;
	}
	.vm-os-win {
		position: absolute;
		left: 7%;
		top: 11%;
		width: 54%;
		height: 54%;
		border-radius: 7px;
		background: var(--card);
		border: 1px solid var(--border);
		box-shadow: var(--shadow-sm);
		display: flex;
		flex-direction: column;
		overflow: hidden;
		animation: vm-float-a 5.6s ease-in-out infinite;
	}
	.vm-win-bar {
		height: 14px;
		padding: 0 6px;
		background: var(--muted);
		border-bottom: 1px solid var(--border);
		display: flex;
		align-items: center;
		gap: 3px;
		flex: none;
	}
	.vm-dot {
		width: 4px;
		height: 4px;
		border-radius: 9999px;
		background: color-mix(in srgb, var(--foreground) 28%, transparent);
	}
	.vm-win-title {
		width: 34%;
		height: 3px;
		margin-left: 5px;
		border-radius: 9999px;
		background: color-mix(in srgb, var(--foreground) 16%, transparent);
	}
	.vm-win-body {
		flex: 1;
		display: grid;
		grid-template-columns: 28% 1fr;
		gap: 6px;
		padding: 7px;
	}
	.vm-win-side {
		display: flex;
		flex-direction: column;
		gap: 4px;
		padding-right: 6px;
		border-right: 1px solid var(--border);
	}
	.vm-win-side span {
		height: 4px;
		border-radius: 2px;
		background: color-mix(in srgb, var(--foreground) 14%, transparent);
	}
	.vm-win-side span:first-child {
		width: 85%;
		background: color-mix(in srgb, var(--foreground) 32%, transparent);
	}
	.vm-win-side span:nth-child(2) {
		width: 65%;
	}
	.vm-win-side span:nth-child(3) {
		width: 72%;
	}
	.vm-win-main {
		display: flex;
		flex-direction: column;
		gap: 5px;
	}
	.vm-win-main span {
		height: 5px;
		border-radius: 2px;
		background: var(--muted);
	}
	.vm-win-main .b1 {
		width: 58%;
		background: color-mix(in srgb, var(--foreground) 24%, transparent);
	}
	.vm-win-main .b2 {
		width: 88%;
	}
	.vm-win-main .b3 {
		width: 70%;
	}
	.vm-term {
		position: absolute;
		right: 6%;
		bottom: 18%;
		width: 48%;
		height: 50%;
		border-radius: 7px;
		background: var(--console-background);
		border: 1px solid var(--console-border);
		box-shadow: var(--shadow-md);
		display: flex;
		flex-direction: column;
		overflow: hidden;
		animation: vm-float-b 6.4s ease-in-out -1.8s infinite;
	}
	.vm-term-bar {
		height: 13px;
		padding: 0 6px;
		background: var(--console-toolbar);
		border-bottom: 1px solid var(--console-border);
		display: flex;
		align-items: center;
		gap: 3px;
		flex: none;
	}
	.vm-term-dot {
		width: 3.5px;
		height: 3.5px;
		border-radius: 9999px;
		background: color-mix(in srgb, var(--console-foreground) 30%, transparent);
	}
	.vm-term-led {
		width: 4px;
		height: 4px;
		border-radius: 9999px;
		margin-left: auto;
		background: var(--console-status-running);
		animation: vm-pulse 2.6s ease-in-out infinite;
	}
	.vm-term-lines {
		flex: 1;
		padding: 7px 8px;
		display: flex;
		flex-direction: column;
		justify-content: center;
		gap: 5px;
	}
	.tl {
		display: block;
		height: 3.5px;
		border-radius: 2px;
		background: color-mix(in srgb, var(--console-foreground) 38%, transparent);
	}
	.tl-cmd {
		width: 56%;
		background: color-mix(in srgb, var(--console-foreground-strong) 72%, transparent);
	}
	.tl-out1 {
		width: 78%;
	}
	.tl-out2 {
		width: 44%;
	}
	.tl-prompt {
		display: flex;
		align-items: center;
		gap: 4px;
	}
	.tl-in {
		width: 38%;
		background: var(--console-status-running);
	}
	.vm-cursor {
		width: 5px;
		height: 8px;
		border-radius: 1px;
		background: var(--console-foreground-strong);
		flex: none;
		animation: vm-blink 1.1s steps(2, start) infinite;
	}
	.vm-dock {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		height: 13%;
		padding: 0 10px;
		background: color-mix(in srgb, var(--foreground) 8%, var(--card));
		border-top: 1px solid color-mix(in srgb, var(--foreground) 10%, transparent);
		display: flex;
		align-items: center;
		justify-content: space-between;
	}
	.vm-dock-pill {
		width: 24%;
		height: 4px;
		border-radius: 9999px;
		background: color-mix(in srgb, var(--foreground) 24%, transparent);
	}
	.vm-dock-dot {
		width: 5px;
		height: 5px;
		border-radius: 9999px;
		background: var(--status-running);
		animation: vm-pulse 2.6s ease-in-out infinite;
	}
	.vm-stand {
		position: absolute;
		left: 34%;
		right: 34%;
		bottom: 0;
		height: 5px;
		border-radius: 9999px;
		background: var(--foreground);
	}
	@keyframes welcome-enter {
		from {
			opacity: 0;
			transform: translateY(8px);
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	@keyframes vm-float-a {
		0%,
		100% {
			transform: translateY(0);
		}
		50% {
			transform: translateY(-3px);
		}
	}
	@keyframes vm-float-b {
		0%,
		100% {
			transform: translateY(0);
		}
		50% {
			transform: translateY(3px);
		}
	}
	@keyframes vm-scan {
		0%,
		15% {
			transform: translateY(0);
			opacity: 0;
		}
		30% {
			opacity: 1;
		}
		75% {
			opacity: 0.9;
		}
		90%,
		100% {
			transform: translateY(420%);
			opacity: 0;
		}
	}
	@keyframes vm-blink {
		0%,
		49% {
			opacity: 1;
		}
		50%,
		100% {
			opacity: 0;
		}
	}
	@keyframes vm-pulse {
		0%,
		100% {
			opacity: 1;
		}
		50% {
			opacity: 0.45;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.welcome-copy,
		.vm-stage,
		.vm-os-win,
		.vm-term,
		.vm-scan,
		.vm-cursor,
		.vm-term-led,
		.vm-dock-dot {
			animation: none;
		}
		.vm-scan {
			display: none;
		}
		.vm-cursor,
		.vm-term-led,
		.vm-dock-dot {
			opacity: 1;
		}
	}
</style>
