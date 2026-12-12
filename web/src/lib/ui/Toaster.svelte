<script lang="ts">
	import { flip } from 'svelte/animate';
	import { cubicOut } from 'svelte/easing';
	import { fly } from 'svelte/transition';
	import { joinSentences } from '#lib/api/errors.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { toasts, type Toast } from '#lib/data/toasts.svelte.js';
	import { timeLeft } from '#lib/domain/format.js';
	import Icon from './Icon.svelte';
	import Progress from './Progress.svelte';
	import Spinner from './Spinner.svelte';

	function jobOf(t: Toast) {
		return t.jobId ? jobs.byId[t.jobId] : undefined;
	}

	function reducedMotion() {
		return (
			typeof window !== 'undefined' &&
			typeof window.matchMedia === 'function' &&
			window.matchMedia('(prefers-reduced-motion: reduce)').matches
		);
	}

	function toastIn(node: Element) {
		if (reducedMotion()) return { duration: 0 };
		return fly(node, { y: 12, x: 18, duration: 220, easing: cubicOut, opacity: 0 });
	}

	function toastOut(node: Element) {
		if (reducedMotion()) return { duration: 0 };
		return fly(node, { x: 24, duration: 150, easing: cubicOut, opacity: 0 });
	}

	// Screen readers: announce each new toast once, through regions that exist before the
	// text arrives (a role=status added together with its text is often not read), never
	// re-announcing older toasts on dismiss and still announcing identical repeat messages.
	const say = (t: Toast) => joinSentences(t.title, t.kind === 'job' ? '' : t.body, t.hint);

	let polite = $state('');
	let assertive = $state('');
	let politeSeq = $state(0);
	let assertiveSeq = $state(0);
	let nextSeq = 0;
	let lastAnnouncedId = 0;
	let announcedKind: Record<number, Toast['kind']> = {};

	$effect(() => {
		const list = toasts.list;
		const nextKinds: Record<number, Toast['kind']> = {};
		let next: Toast | undefined;
		for (const t of list) {
			if (t.id > lastAnnouncedId) {
				lastAnnouncedId = t.id;
				nextKinds[t.id] = t.kind;
				next = t;
			} else {
				const prevKind = announcedKind[t.id];
				nextKinds[t.id] = t.kind;
				if (prevKind && prevKind !== t.kind) {
					next = t;
				}
			}
		}
		announcedKind = nextKinds;
		if (!next) return;

		const msg = say(next);
		if (next.kind === 'error') {
			assertive = msg;
			assertiveSeq = ++nextSeq;
		} else {
			polite = msg;
			politeSeq = ++nextSeq;
		}
	});
</script>

<div class="sr-only" aria-live="polite" aria-atomic="true">
	{#key politeSeq}<span>{polite}</span>{/key}
</div>
<div class="sr-only" aria-live="assertive" aria-atomic="true">
	{#key assertiveSeq}<span>{assertive}</span>{/key}
</div>

<section class="toasts" aria-label="Notifications">
	{#each toasts.visible as t (t.id)}
		{@const job = jobOf(t)}
		<div
			class="toast"
			in:toastIn
			out:toastOut
			animate:flip={{ duration: reducedMotion() ? 0 : 200, easing: cubicOut }}
		>
			<span style="padding-top:2px;flex:none">
				{#if t.kind === 'job'}
					<Spinner size={16} style="color:var(--status-busy)" />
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
				<div class="wrap-any" style="font-weight:600">{t.title}</div>
				{#if job}
					<div class="sm muted wrap-any" style="line-height:1.45">
						{job.message}{#if job.eta_seconds !== null}, {timeLeft(job.eta_seconds)}{/if}. Safe to
						leave this page.
					</div>
					<Progress value={job.state === 'queued' ? null : job.progress} label={t.title} />
				{:else}
					{#if t.body}<div class="sm muted wrap-any" style="line-height:1.45">{t.body}</div>{/if}
					{#if t.hint}<div class="sm wrap-any" style="line-height:1.45">{t.hint}</div>{/if}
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
