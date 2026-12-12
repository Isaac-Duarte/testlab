<script lang="ts">
	// A machine being created: labd's steps for its create job, the job's log (from labd,
	// so it's there after a reload or from another tab), and what to expect.
	import type { Job } from '#lib/api/types/Job.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { cancelJob } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { catalogQuery, getSession, jobLogQuery } from '#lib/data/queries.svelte.js';
	import { choiceFrom, kindOf, opensTerminal, osLabel } from '#lib/domain/catalog.js';
	import { gb, timeLeft } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import { createPlan, planIndex } from '#lib/domain/create-plan.js';

	let {
		m,
		job,
		canAct,
		cancelOpen = $bindable(false)
	}: { m: Machine; job: Job | undefined; canAct: boolean; cancelOpen?: boolean } = $props();
	const session = getSession();

	const cat = catalogQuery();
	const entry = $derived(cat.data?.os.find((o) => o.id === m.os_variant));
	const choice = $derived(
		entry ? choiceFrom(entry) : { kind: kindOf(m.os), name: osLabel(m), minutes: null }
	);
	const windows = $derived(m.os === 'windows');
	const plan = $derived(createPlan(choice, true, job));
	const at = $derived(planIndex(job, plan.length));
	const pct = $derived(
		job?.progress !== null && job?.progress !== undefined ? Math.round(job.progress * 100) : null
	);
	const eta = $derived(
		job?.eta_seconds !== null && job?.eta_seconds !== undefined
			? timeLeft(job.eta_seconds)
			: choice.minutes
				? `About ${choice.minutes} min in total`
				: ''
	);
	// The server's log; refetched under a stable query key whenever the job reports something new.
	const log = jobLogQuery(
		() => job?.id,
		50,
		() => !!job
	);
	let lastLogJobId: string | undefined;
	let lastLogTick: string | undefined;
	$effect(() => {
		const jid = job?.id;
		const tick = job?.updated_at;
		if (jid !== lastLogJobId) {
			lastLogJobId = jid;
			lastLogTick = tick;
			return;
		}
		if (tick && lastLogTick !== undefined && tick !== lastLogTick) {
			void log.refetch();
		}
		lastLogTick = tick;
	});
	const lines = $derived((log.data ?? (job ? (jobs.log[job.id] ?? []) : [])).slice(-8));
	const openLabel = $derived(opensTerminal(m) ? 'Open terminal' : 'Open desktop');
	const clock = (iso: string) =>
		new Date(iso).toLocaleTimeString(undefined, {
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit',
			hour12: false
		});
	const specs = $derived([
		['System', osLabel(m)],
		[
			'Size',
			`${gb(m.resources.memory_mib)} RAM, ${m.resources.vcpus} vCPU, disk up to ${m.resources.disk_gib} GB`
		],
		['Owner', session.nameOf(m.owner_id, m.owner_login)],
		[
			'Deletes itself',
			m.expires_at
				? `On ${new Date(m.expires_at).toLocaleDateString(undefined, { dateStyle: 'medium' })}`
				: 'Never'
		]
	]);
</script>

<div class="split">
	<section class="card pad grow stack" style="gap:18px" aria-labelledby="setup-t">
		<div
			style="display:flex;justify-content:space-between;gap:12px;align-items:center;flex-wrap:wrap"
		>
			<h2 id="setup-t" class="sec-title">Setting up the machine</h2>
			<div class="row" style="gap:10px">
				<span class="sm muted">{job?.state === 'queued' ? 'Queued' : eta}</span>
				{#if canAct && job && (job.step_index ?? 0) >= 1}
					<a class="btn btn-sec btn-sm" href="/machines/{encodeURIComponent(m.id)}/console?watch=1">
						<Icon name="eye" size={14} />Watch screen
					</a>
				{/if}
			</div>
		</div>
		<Progress
			value={job && job.state !== 'queued' ? job.progress : null}
			label="Creating {m.name}"
			size="thick"
		/>
		<ol class="plain stack" style="gap:14px">
			{#each plan as step, i (step.label)}
				{@const done = i < at}
				{@const now = i === at}
				<li
					style="display:grid;grid-template-columns:24px minmax(0,1fr) auto;gap:12px;align-items:start"
					aria-current={now ? 'step' : undefined}
				>
					<span
						class="step-dot"
						style:background={done
							? 'var(--status-running-soft)'
							: now
								? 'var(--status-busy-soft)'
								: 'transparent'}
						style:color={done ? 'var(--status-running)' : 'var(--status-busy)'}
						style:border={i > at ? '1.5px solid var(--input)' : '0'}
					>
						{#if done}<Icon name="check" size={13} stroke={3} />{:else if now}<Spinner
								size={14}
							/>{/if}
					</span>
					<span class="stack" style="gap:2px">
						<span
							style="font-weight:{now ? 600 : 400};color:{i > at
								? 'var(--muted-foreground)'
								: 'var(--foreground)'}"
						>
							Step {i + 1} of {plan.length}: {step.label.charAt(0).toLowerCase() +
								step.label.slice(1)}
						</span>
						{#if now}<span class="xs muted">{step.help}</span>{/if}
					</span>
					<span class="xs muted num nowrap">
						{done ? 'done' : now ? (pct !== null ? `${pct}%` : 'now') : ''}
					</span>
				</li>
			{/each}
		</ol>
		<div class="stack" style="gap:8px">
			<div
				style="display:flex;justify-content:space-between;gap:8px;align-items:baseline;flex-wrap:wrap"
			>
				<h3 class="sm" style="font-family:var(--font-sans);letter-spacing:0;font-weight:600">
					Live log
				</h3>
				<span class="xs muted">Server progress</span>
			</div>
			<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
			<div
				class="cmd"
				role="log"
				aria-live="polite"
				tabindex="0"
				aria-label="Creation log"
				style="white-space:pre-wrap;max-height:180px;overflow:auto"
			>
				{#each lines as l, i (i)}<div style="display:flex;gap:14px">
						<span style="opacity:0.6;flex:none">{clock(l.at)}</span><span>{l.message}</span>
					</div>{:else}<span style="opacity:0.6">Waiting for the first update…</span>{/each}
			</div>
			<span class="xs muted">Server-side steps only. In-guest logs are not available yet.</span>
		</div>
	</section>
	<aside class="card pad side-col stack" style="gap:14px" aria-labelledby="wait-t">
		<h2 id="wait-t" class="sec-title">While you wait</h2>
		{#if windows}
			<div class="note info" role="note" style="margin:0">
				<Icon name="clock" />
				<span>
					Windows takes about {choice.minutes ?? 8} minutes, including
					<b style="font-weight:600">one automatic restart</b>. Progress can stall for several
					minutes; that’s normal.
				</span>
			</div>
		{/if}
		<p class="sm">You can close this tab. Progress shows on the machine’s card.</p>
		<dl class="stack" style="gap:8px;font-size:13px;margin:0">
			{#each specs as [k, v], i (k)}
				<div
					style="display:flex;justify-content:space-between;gap:16px;padding-top:8px;{i
						? 'border-top:1px solid var(--border)'
						: ''}"
				>
					<dt class="muted nowrap">{k}</dt>
					<dd style="margin:0;text-align:right;overflow-wrap:anywhere">{v}</dd>
				</div>
			{/each}
		</dl>
		<div class="note">
			<span>
				<b style="font-weight:600">{openLabel}</b> appears here and on its card when it’s ready.
			</span>
		</div>
	</aside>
</div>

{#if canAct && job}
	<Dialog
		bind:open={cancelOpen}
		alert
		title="Stop creating {m.name}?"
		description="The partly built machine is deleted and its RAM and disk are freed."
	>
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (cancelOpen = false)}>
				Keep creating
			</button>
			<button
				type="button"
				class="btn btn-des"
				onclick={() => {
					cancelOpen = false;
					void cancelJob(job, `creating ${m.name}`);
				}}
			>
				Stop and delete
			</button>
		{/snippet}
	</Dialog>
{/if}

<style>
	.step-dot {
		width: 24px;
		height: 24px;
		border-radius: 9999px;
		display: grid;
		place-items: center;
	}
</style>
