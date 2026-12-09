<script lang="ts">
	import { joinSentences } from '#lib/api/errors.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { toasts, type Toast } from '#lib/data/toasts.svelte.js';
	import { timeLeft } from '#lib/domain/format.js';
	import Icon from './Icon.svelte';
	import Progress from './Progress.svelte';

	function jobOf(t: Toast) {
		return t.jobId ? jobs.byId[t.jobId] : undefined;
	}

	// Screen readers: announce each new toast once, through regions that exist before the
	// text arrives (a role=status added together with its text is often not read), and never
	// the job toasts' ticking progress.
	const newest = $derived(toasts.list[toasts.list.length - 1]);
	const say = (t: Toast | undefined) =>
		t ? joinSentences(t.title, t.kind === 'job' ? '' : t.body, t.hint) : '';
	const polite = $derived(newest && newest.kind !== 'error' ? say(newest) : '');
	const assertive = $derived(newest?.kind === 'error' ? say(newest) : '');
</script>

<div class="sr-only" aria-live="polite" aria-atomic="true">{polite}</div>
<div class="sr-only" aria-live="assertive" aria-atomic="true">{assertive}</div>

<section class="toasts" aria-label="Notifications">
	{#each toasts.visible as t (t.id)}
		{@const job = jobOf(t)}
		<div class="toast">
			<span style="padding-top:2px;flex:none">
				{#if t.kind === 'job'}
					<svg
						class="spin"
						width="16"
						height="16"
						viewBox="0 0 16 16"
						fill="none"
						aria-hidden="true"
						style="color:var(--status-busy)"
					>
						<circle cx="8" cy="8" r="6" stroke="currentColor" stroke-opacity="0.3" stroke-width="2"
						></circle><path
							d="M14 8a6 6 0 0 0-6-6"
							stroke="currentColor"
							stroke-width="2"
							stroke-linecap="round"
						></path>
					</svg>
				{:else if t.kind === 'success'}
					<span style="color:var(--status-running)">
						<Icon name="check" size={18} stroke={2.4} />
					</span>
				{:else if t.kind === 'error'}
					<span style="color:var(--status-error)"><Icon name="warning" size={18} /></span>
				{:else}
					<span style="color:var(--muted-foreground)"><Icon name="info" size={18} /></span>
				{/if}
			</span>
			<div class="stack" style="flex:1;gap:6px;min-width:0">
				<div style="font-weight:600">{t.title}</div>
				{#if job}
					<div class="sm muted" style="line-height:1.45">
						{job.message}{#if job.eta_seconds !== null}, {timeLeft(job.eta_seconds)}{/if}. Safe to
						leave this page.
					</div>
					<Progress value={job.state === 'queued' ? null : job.progress} label={t.title} />
				{:else}
					{#if t.body}<div class="sm muted" style="line-height:1.45">{t.body}</div>{/if}
					{#if t.hint}<div class="sm" style="line-height:1.45">{t.hint}</div>{/if}
				{/if}
				{#if t.actions?.length}
					<div class="row" style="gap:6px">
						{#each t.actions as a (a.label)}
							<button
								type="button"
								class="btn btn-sec btn-sm"
								onclick={() => {
									toasts.dismiss(t.id);
									a.run();
								}}
							>
								{a.label}
							</button>
						{/each}
					</div>
				{/if}
			</div>
			<button
				type="button"
				class="btn btn-gh btn-sm btn-icon"
				aria-label="Dismiss"
				style="color:var(--muted-foreground)"
				onclick={() => toasts.dismiss(t.id)}
			>
				<Icon name="x" size={15} />
			</button>
		</div>
	{/each}
</section>
