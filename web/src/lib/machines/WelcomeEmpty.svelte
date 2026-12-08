<script lang="ts">
	// First day: say what a machine is, show the three steps, offer one main action. Right
	// after install nothing can be created yet: admins are sent to Images to prepare a base
	// image first, members are told an admin has to.
	import { catalogQuery, getSession } from '#lib/data/queries.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';

	let { name, teamCount, onteam }: { name: string; teamCount: number; onteam: () => void } = $props();
	const session = getSession();
	const cat = catalogQuery();
	// Unknown while loading: assume machines can be created (the usual case).
	const nothingYet = $derived(!!cat.data && !cat.data.os.some((o) => o.available));
	const quickest = $derived(cat.data?.os.filter((o) => o.available).sort((a, b) => a.minutes - b.minutes)[0]);
</script>

<section class="card" aria-labelledby="welcome-t" style="padding:40px clamp(20px,5vw,56px);display:grid;grid-template-columns:repeat(auto-fit,minmax(300px,1fr));gap:40px;align-items:center">
	<div class="stack" style="gap:18px">
		<span class="chip accent" style="align-self:flex-start;height:auto;min-height:22px;white-space:normal;padding:3px 10px"
			>Welcome, {name}. You’re signed in through Tailscale, so there’s no password.</span
		>
		<h2 id="welcome-t" style="font-size:var(--text-3xl);line-height:40px">You don’t have any machines yet</h2>
		<p style="font-size:16px;line-height:24px;color:var(--muted-foreground);max-width:460px">
			A machine is a fresh computer you can break on purpose. It runs on the team’s shared host, and creating one takes {quickest && quickest.minutes <= 1 ? 'under a minute' : 'a few minutes'}.
		</p>
		{#if nothingYet}
			<div class="note info" role="note" style="max-width:520px">
				<Icon name="info" />
				<span>
					{#if session.isAdmin}
						<b style="font-weight:600">First, one setup step.</b> Every machine is a copy of a base image, and Testlab doesn’t have one yet. On Images, download Ubuntu Server (a few minutes) or build Windows 11 (about 15 minutes).
					{:else}
						<b style="font-weight:600">Not quite ready.</b> An admin still needs to prepare the first base image. Ask an admin; once they have, you can create machines here.
					{/if}
				</span>
			</div>
		{/if}
		<ol class="plain stack" style="gap:12px">
			{#each ['Pick an operating system, like Windows 11', 'Pick a size that fits the host', 'Open its desktop here in the browser'] as step, i (step)}
				<li style="display:flex;gap:12px;align-items:center">
					<span class="avatar" style="width:28px;height:28px;font-size:13px" aria-hidden="true">{i + 1}</span>{step}
				</li>
			{/each}
		</ol>
		<div class="row" style="padding-top:4px">
			{#if nothingYet && session.isAdmin}
				<a class="btn btn-pri btn-lg" href="/images">Set up a base image</a>
			{:else}
				<a class="btn btn-pri btn-lg" href="/machines/new">Create your first machine</a>
			{/if}
			<a class="btn btn-gh btn-lg" href="/help">How do test machines work?</a>
		</div>
		{#if teamCount > 0}
			<p class="sm muted">
				Your team already has {teamCount === 1 ? '1 machine' : `${teamCount} machines`} you can see. Look at them under
				<button type="button" class="link-btn" onclick={onteam}>Team</button>; only their owners and admins can change them.
			</p>
		{/if}
	</div>
	<div aria-hidden="true" style="position:relative;aspect-ratio:4/3;border-radius:14px;background:var(--muted);border:1px solid var(--border);overflow:hidden">
		<div style="position:absolute;left:9%;top:11%;width:82%;height:66%;border-radius:12px;border:3px solid var(--foreground);background:var(--card);overflow:hidden">
			<div style="position:absolute;left:0;right:0;bottom:0;height:44%;background:color-mix(in srgb, var(--primary) 26%, var(--card))"></div>
			<div style="position:absolute;left:8%;top:12%;width:42%;height:30%;border-radius:6px;background:var(--os-windows-soft);border:1px solid var(--border)">
				<div style="height:7px;background:var(--os-windows);border-radius:6px 6px 0 0"></div>
			</div>
			<div style="position:absolute;right:8%;top:20%;width:30%;height:22%;border-radius:6px;background:var(--os-linux-soft);border:1px solid var(--border)"></div>
		</div>
		<div style="position:absolute;left:38%;right:38%;bottom:12%;height:5px;border-radius:9999px;background:var(--foreground)"></div>
	</div>
</section>
