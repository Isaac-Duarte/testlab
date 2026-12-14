<script lang="ts">
	// First day: say what a machine is, show the three steps, offer one main action.
	import { catalogQuery, getSession } from '#lib/data/queries.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';

	let { name, teamCount, onteam }: { name: string; teamCount: number; onteam: () => void } =
		$props();
	const session = getSession();
	const cat = catalogQuery();
	const nothingYet = $derived(!!cat.data && !cat.data.os.some((o) => o.available));
	const quickest = $derived(
		cat.data?.os.filter((o) => o.available).sort((a, b) => a.minutes - b.minutes)[0]
	);
</script>

<section class="card welcome-card" aria-labelledby="welcome-t">
	<div class="stack min-0" style="gap:18px">
		<span
			class="chip accent"
			style="align-self:flex-start;height:auto;min-height:22px;white-space:normal;padding:3px 10px"
		>
			Welcome, {name}
		</span>
		<h2 id="welcome-t" style="font-size:var(--text-3xl);line-height:40px">No machines yet</h2>
		<p style="font-size:16px;line-height:24px;color:var(--muted-foreground);max-width:460px">
			A machine is a disposable VM on a compute node. Creating one takes {quickest &&
			quickest.minutes <= 1
				? 'under a minute'
				: 'a few minutes'}.
		</p>
		{#if nothingYet}
			<div class="note info" role="note" style="max-width:520px">
				<Icon name="info" />
				<span>
					{#if session.canManageInfra}
						<b style="font-weight:600">No base image yet.</b> Every machine is a copy of one. On Images,
						download Ubuntu Server (a few minutes) or build Windows 11 (about 15 minutes).
					{:else}
						<b style="font-weight:600">No base image yet.</b> An admin or operator needs to prepare one
						before machines can be created.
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
			{#if nothingYet && session.canManageInfra}
				<a class="btn btn-pri btn-lg" href="/images">Set up a base image</a>
			{:else if !nothingYet && session.canWriteMachines}
				<a class="btn btn-pri btn-lg" href="/machines/new" data-tour="new-machine">
					Create your first machine
				</a>
			{/if}
			<a class="btn btn-gh btn-lg" href="/help">How machines work</a>
		</div>
		{#if teamCount > 0}
			<p class="sm muted">
				{teamCount === 1 ? '1 machine' : `${teamCount} machines`} shared with you belong to others. See
				them under
				<button type="button" class="link-btn" onclick={onteam}>Shared</button>.
			</p>
		{/if}
	</div>

	<div class="vm-stage" aria-hidden="true">
		<svg viewBox="0 0 360 270" width="100%" height="100%" aria-hidden="true">
			<!-- Monitor frame -->
			<rect
				x="44"
				y="34"
				width="272"
				height="178"
				rx="12"
				fill="var(--card)"
				stroke="var(--border)"
				stroke-width="1.5"
			/>
			<rect
				x="54"
				y="44"
				width="252"
				height="158"
				rx="7"
				fill="var(--background)"
				stroke="var(--border)"
			/>
			<!-- OS window -->
			<rect
				x="68"
				y="58"
				width="144"
				height="92"
				rx="6"
				fill="var(--card)"
				stroke="var(--border)"
			/>
			<line x1="68" y1="74" x2="212" y2="74" stroke="var(--border)" />
			<circle cx="78" cy="66" r="2.5" fill="var(--muted-foreground)" opacity="0.5" />
			<circle cx="87" cy="66" r="2.5" fill="var(--muted-foreground)" opacity="0.5" />
			<circle cx="96" cy="66" r="2.5" fill="var(--muted-foreground)" opacity="0.5" />
			<rect x="78" y="84" width="32" height="54" rx="3" fill="var(--muted)" />
			<rect x="118" y="86" width="80" height="8" rx="2" fill="var(--muted)" />
			<rect x="118" y="100" width="60" height="8" rx="2" fill="var(--muted)" />
			<rect x="118" y="114" width="72" height="8" rx="2" fill="var(--muted)" />
			<!-- Terminal overlay -->
			<rect
				x="156"
				y="104"
				width="136"
				height="82"
				rx="6"
				fill="var(--console-background)"
				stroke="var(--console-border)"
			/>
			<circle cx="168" cy="116" r="2.5" fill="var(--console-status-running)" />
			<rect
				x="168"
				y="128"
				width="68"
				height="5"
				rx="2"
				fill="var(--console-foreground)"
				opacity="0.7"
			/>
			<rect
				x="168"
				y="140"
				width="96"
				height="5"
				rx="2"
				fill="var(--console-muted)"
				opacity="0.6"
			/>
			<rect
				x="168"
				y="152"
				width="54"
				height="5"
				rx="2"
				fill="var(--console-muted)"
				opacity="0.5"
			/>
			<rect
				x="168"
				y="164"
				width="40"
				height="5"
				rx="2"
				fill="var(--console-status-running)"
				opacity="0.85"
			/>
			<!-- Stand -->
			<rect x="158" y="212" width="44" height="14" fill="var(--border)" />
			<rect x="132" y="226" width="96" height="6" rx="3" fill="var(--border)" />
		</svg>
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
	.vm-stage {
		aspect-ratio: 4 / 3;
		border-radius: 14px;
		border: 1px solid var(--border);
		background:
			radial-gradient(color-mix(in srgb, var(--foreground) 8%, transparent) 1px, transparent 1px) 0
				0 / 18px 18px,
			var(--muted);
		overflow: hidden;
		pointer-events: none;
	}
	.vm-stage svg {
		display: block;
	}
</style>
