<script lang="ts" module>
	import type { OsChoice } from '#lib/domain/catalog.js';

	/** The steps of creating a machine, shared by the wizard, the card and this page. */
	export function createPlan(choice: Pick<OsChoice, 'kind' | 'name'> | undefined, clean: boolean): { label: string; help: string; does: string }[] {
		const win = choice?.kind === 'win';
		const plan = [
			{ label: 'Copying the image', help: `Copies the ${choice?.name ?? 'system'} image from the image library.`, does: `copies the ${choice?.name ?? 'system'} image` },
			win
				? { label: 'Running Windows setup', help: 'Windows installs itself and restarts a few times. The screen stays dark; that’s normal.', does: 'runs Windows setup' }
				: { label: 'Running first-boot setup', help: 'The system starts for the first time and sets itself up.', does: 'runs first-boot setup' }
		];
		if (clean) plan.push({ label: 'Taking the clean snapshot', help: 'Saves the fresh machine so you can always reset to it.', does: 'takes the clean snapshot' });
		return plan;
	}

	/** Where a create job is in that plan. labd reports "Creating the machine" (10%), then "Starting the machine" (70%). */
	export function planIndex(progress: number | null | undefined, finished = false): number {
		if (finished) return 2;
		return (progress ?? 0) >= 0.7 ? 1 : 0;
	}
</script>

<script lang="ts">
	import type { Job } from '#lib/api/types/Job.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { cancelJob } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { opensTerminal, osChoice, osLabel } from '#lib/domain/catalog.js';
	import { gb, timeLeft } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import { cleanAfterCreate } from '#lib/data/pending-clean.js';

	let { m, job, canAct, cancelOpen = $bindable(false) }: { m: Machine; job: Job | undefined; canAct: boolean; cancelOpen?: boolean } = $props();
	const session = getSession();

	const choice = $derived(osChoice(m.os_variant));
	const plan = $derived(createPlan(choice, cleanAfterCreate.has(m.id)));
	const at = $derived(planIndex(job?.progress));
	const pct = $derived(job?.progress != null ? Math.round(job.progress * 100) : null);
	const eta = $derived(job?.eta_seconds != null ? timeLeft(job.eta_seconds) : choice ? `About ${choice.minutes} min in total` : '');
	const lines = $derived((job ? (jobs.log[job.id] ?? []) : []).slice(-6));
	const openLabel = $derived(opensTerminal(m) ? 'Open terminal' : 'Open desktop');
	const clock = (iso: string) => new Date(iso).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false });
	const specs = $derived([
		['System', osLabel(m)],
		['Size', `${gb(m.resources.memory_mib)} RAM, ${m.resources.vcpus} vCPU, disk up to ${m.resources.disk_gib} GB`],
		['Graphics card', m.gpu ? 'Shared graphics card' : 'Not used'],
		['Owner', session.nameOf(m.owner_id, m.owner_login)],
		['Deletes itself', m.expires_at ? 'Yes' : 'Never. Stays until you delete it.']
	]);
</script>

<div class="split">
	<section class="card pad grow stack" style="gap:18px" aria-labelledby="setup-t">
		<div style="display:flex;justify-content:space-between;gap:12px;align-items:baseline;flex-wrap:wrap">
			<h2 id="setup-t" class="sec-title">Setting up the machine</h2>
			<span class="sm muted">{job?.state === 'queued' ? 'Waiting for the host to start it' : eta}</span>
		</div>
		<Progress value={job && job.state !== 'queued' ? job.progress : null} label="Creating {m.name}" size="thick" />
		<ol class="plain stack" style="gap:14px">
			{#each plan as step, i (step.label)}
				{@const done = i < at}
				{@const now = i === at}
				<li style="display:grid;grid-template-columns:24px minmax(0,1fr) auto;gap:12px;align-items:start" aria-current={now ? 'step' : undefined}>
					<span
						class="step-dot"
						style:background={done ? 'var(--status-running-soft)' : now ? 'var(--status-busy-soft)' : 'transparent'}
						style:color={done ? 'var(--status-running)' : 'var(--status-busy)'}
						style:border={i > at ? '1.5px solid var(--input)' : '0'}
					>
						{#if done}<Icon name="check" size={13} stroke={3} />{:else if now}<svg class="spin" width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true"><circle cx="8" cy="8" r="6" stroke="currentColor" stroke-opacity="0.3" stroke-width="2" /><path d="M14 8a6 6 0 0 0-6-6" stroke="currentColor" stroke-width="2" stroke-linecap="round" /></svg>{/if}
					</span>
					<span class="stack" style="gap:2px">
						<span style="font-weight:{now ? 600 : 400};color:{i > at ? 'var(--muted-foreground)' : 'var(--foreground)'}">Step {i + 1} of {plan.length}: {step.label.charAt(0).toLowerCase() + step.label.slice(1)}</span>
						{#if now}<span class="xs muted">{step.help}</span>{/if}
					</span>
					<span class="xs muted num nowrap">{done ? 'done' : now ? (pct != null ? `${pct}%` : 'now') : ''}</span>
				</li>
			{/each}
		</ol>
		<div class="stack" style="gap:8px">
			<div style="display:flex;justify-content:space-between;gap:8px;align-items:baseline;flex-wrap:wrap">
				<h3 class="sm" style="font-family:var(--font-sans);letter-spacing:0;font-weight:600">Live log</h3>
				<span class="xs muted">What the server reported, as it works</span>
			</div>
			<div class="cmd" role="log" aria-live="polite" aria-label="Creation log" style="white-space:pre-wrap;max-height:180px;overflow:auto">
				{#each lines as l, i (i)}<div style="display:flex;gap:14px"><span style="opacity:0.6;flex:none">{clock(l.at)}</span><span>{l.message}</span></div>{:else}<span style="opacity:0.6">Waiting for the first update…</span>{/each}
			</div>
			<span class="xs muted">A detailed setup log from inside the machine arrives in a later release.</span>
		</div>
	</section>
	<aside class="card pad side-col stack" style="gap:14px" aria-labelledby="wait-t">
		<h2 id="wait-t" class="sec-title">While you wait</h2>
		<p class="sm">You can close this tab. {m.name} keeps building on the server, and its card on Machines shows the progress.</p>
		<dl class="stack" style="gap:8px;font-size:13px;margin:0">
			{#each specs as [k, v], i (k)}
				<div style="display:flex;justify-content:space-between;gap:16px;padding-top:8px;{i ? 'border-top:1px solid var(--border)' : ''}">
					<dt class="muted nowrap">{k}</dt>
					<dd style="margin:0;text-align:right;overflow-wrap:anywhere">{v}</dd>
				</div>
			{/each}
		</dl>
		<div class="note"><span>When it’s ready, <b style="font-weight:600">{openLabel}</b> appears here and on its card.</span></div>
	</aside>
</div>

{#if canAct && job}
	<Dialog bind:open={cancelOpen} alert title="Stop creating {m.name}?" description="The half-built machine is deleted. The RAM and disk it was holding go back to the team. You can create it again any time.">
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (cancelOpen = false)}>Keep creating</button>
			<button
				type="button"
				class="btn btn-des"
				onclick={() => {
					cancelOpen = false;
					void cancelJob(job, `creating ${m.name}`);
				}}>Stop and delete</button
			>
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
