<script lang="ts">
	// First-login tour: five short steps. A modal dialog (Bits UI: focus trap, Escape
	// skips, focus returns), placed next to the element it talks about, which gets a ring.
	// Phones: the card sits at the bottom. Elements are found by `data-tour`; a missing one
	// (e.g. not on the Machines page) just centres the card.
	import { Dialog } from 'bits-ui';
	import { onMount } from 'svelte';
	import { tour } from '#lib/data/tour.svelte.js';
	import { catalogQuery, getSession } from '#lib/data/queries.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';

	type Step = { title: string; body: string; anchor?: string; art?: 'actions' };
	const session = getSession();
	const cat = catalogQuery(() => tour.open && session.isAdmin);
	// Fresh install, nothing creatable yet: an admin's next step is a base image on Images,
	// not the New machine button (which isn't there). Members still hear about New machine.
	const noImageYet = $derived(
		session.isAdmin && !!cat.data && !cat.data.os.some((o) => o.available)
	);
	const STEPS: Step[] = $derived([
		{
			title: 'Welcome to Testlab',
			body: 'Create test machines, use them in the browser, snapshot them and reset them. Five short steps; skip any time.'
		},
		{
			title: 'Machines',
			anchor: 'machines',
			body: 'Every machine on this host. Everyone sees them all; you can open your own and shared ones.'
		},
		noImageYet
			? {
					title: 'Set up a base image',
					anchor: 'images',
					body: 'Every machine is a copy of a base image, and there’s none yet. On Images, download Ubuntu Server (a few minutes) or build Windows 11 (about 15 minutes). Then New machine works.'
				}
			: {
					title: 'New machine',
					anchor: 'new-machine',
					body: 'Pick a system and a size, then create it. Ubuntu Server is ready in about a minute, Windows in about 8.'
				},
		{
			title: 'On a machine’s page',
			art: 'actions',
			body: 'Open desktop shows its screen in the browser. Take snapshot saves a point to return to. Reset to clean returns to the machine as it was right after setup.'
		},
		{
			title: 'Help',
			anchor: 'help',
			body: 'Short answers, and links to the full docs. Restart this tour from there.'
		}
	]);

	const step = $derived(STEPS[Math.min(tour.step, STEPS.length - 1)] ?? STEPS[0]);
	const last = $derived(tour.step >= STEPS.length - 1);

	let card = $state<HTMLElement | null>(null);
	let ring = $state<{ top: number; left: number; width: number; height: number } | null>(null);
	let pos = $state<string>('');
	let narrow = $state(false);

	function target(name: string | undefined): HTMLElement | null {
		if (!name) return null;
		for (const el of document.querySelectorAll<HTMLElement>(`[data-tour="${name}"]`)) {
			const r = el.getBoundingClientRect();
			if (r.width > 0 && r.height > 0) return el;
		}
		return null;
	}

	function place() {
		if (!tour.open) return;
		const vw = window.innerWidth;
		const vh = window.innerHeight;
		narrow = vw < 640;
		const el = target(step?.anchor);
		if (!el) {
			ring = null;
			pos = '';
			return;
		}
		const r = el.getBoundingClientRect();
		const pad = 4;
		ring = {
			top: r.top - pad,
			left: r.left - pad,
			width: r.width + 2 * pad,
			height: r.height + 2 * pad
		};
		if (narrow) {
			pos = '';
			return;
		}
		const w = card?.offsetWidth ?? 360;
		const h = card?.offsetHeight ?? 220;
		const gap = 14;
		const clampX = (x: number) => Math.max(16, Math.min(x, vw - w - 16));
		const clampY = (y: number) => Math.max(16, Math.min(y, vh - h - 16));
		if (r.right + gap + w <= vw - 16) pos = `left:${r.right + gap}px;top:${clampY(r.top - 8)}px`;
		else if (r.bottom + gap + h <= vh - 16)
			pos = `left:${clampX(r.left)}px;top:${r.bottom + gap}px`;
		else pos = `left:${clampX(r.left)}px;top:${clampY(r.top - gap - h)}px`;
	}

	// New step: bring its element into view, then place the card.
	$effect(() => {
		if (!tour.open) return;
		const el = target(STEPS[tour.step]?.anchor);
		const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
		el?.scrollIntoView({
			block: 'nearest',
			inline: 'nearest',
			behavior: reduce ? 'auto' : 'smooth'
		});
		place();
		const id = requestAnimationFrame(place);
		return () => cancelAnimationFrame(id);
	});

	// Keep the spotlight and card aligned while the tour is open; stop completely when closed.
	$effect(() => {
		if (!tour.open) return;
		const on = () => place();
		window.addEventListener('resize', on);
		window.addEventListener('scroll', on, true);
		const t = setInterval(place, 400);
		return () => {
			window.removeEventListener('resize', on);
			window.removeEventListener('scroll', on, true);
			clearInterval(t);
		};
	});

	onMount(() => {
		void tour.startIfNew();
	});

	let nextBtn = $state<HTMLButtonElement | null>(null);
	function next() {
		if (last) tour.finish();
		else tour.step += 1;
	}
	function back() {
		if (tour.step > 0) tour.step -= 1;
	}
</script>

<Dialog.Root
	open={tour.open}
	onOpenChange={(o) => {
		if (!o && tour.open) tour.finish();
	}}
>
	<Dialog.Portal>
		{#if tour.open}
			<div
				class="tour-dim"
				class:spot={!!ring}
				aria-hidden="true"
				style={ring
					? `top:${ring.top}px;left:${ring.left}px;width:${ring.width}px;height:${ring.height}px`
					: ''}
			></div>
		{/if}
		<Dialog.Content
			bind:ref={card}
			class="tour-card {narrow ? 'tour-bottom' : ''} {pos ? '' : 'tour-center'}"
			style={narrow ? '' : pos}
			interactOutsideBehavior="ignore"
			preventScroll={false}
			onOpenAutoFocus={(e) => {
				e.preventDefault();
				nextBtn?.focus();
			}}
		>
			{#if step}
				<p class="xs muted tour-count">Step {tour.step + 1} of {STEPS.length}</p>
				<Dialog.Title class="tour-title">{step.title}</Dialog.Title>
				<Dialog.Description class="sm">{step.body}</Dialog.Description>
				{#if step.art === 'actions'}
					<!-- An illustration, not controls: labelled as one, no button shapes, nothing to click. -->
					<figure class="tour-art" aria-hidden="true">
						<figcaption class="xs muted">The buttons, as they look on a machine’s page</figcaption>
						<span class="tour-art-items">
							<span class="tour-art-item"><Icon name="desktop" size={14} />Open desktop</span>
							<span class="tour-art-item"><Icon name="snapshot" size={14} />Take snapshot</span>
							<span class="tour-art-item"><Icon name="undo" size={14} />Reset to clean</span>
						</span>
					</figure>
				{/if}
				<div class="sr-only" aria-live="polite">
					Step {tour.step + 1} of {STEPS.length}: {step.title}
				</div>
			{/if}
			<div class="tour-actions">
				<button type="button" class="btn btn-gh btn-sm" onclick={() => tour.finish()}>
					Skip tour
				</button>
				<span style="flex:1"></span>
				{#if tour.step > 0}<button type="button" class="btn btn-sec btn-sm" onclick={back}>
						Back
					</button>{/if}
				<button type="button" class="btn btn-pri btn-sm" bind:this={nextBtn} onclick={next}>
					{last ? 'Done' : 'Next'}
				</button>
			</div>
		</Dialog.Content>
	</Dialog.Portal>
</Dialog.Root>

<style>
	.tour-dim {
		position: fixed;
		inset: 0;
		z-index: var(--z-dialog);
		background: var(--overlay);
		pointer-events: none;
	}
	.tour-dim.spot {
		inset: auto;
		background: transparent;
		border-radius: var(--radius-md);
		box-shadow:
			0 0 0 2px var(--ring),
			0 0 0 9999px var(--overlay);
	}
	:global(.tour-card) {
		position: fixed;
		z-index: var(--z-dialog);
		width: min(360px, calc(100vw - 24px));
		background: var(--card);
		color: var(--card-foreground);
		border: 1px solid var(--border);
		border-radius: var(--radius-xl);
		box-shadow: var(--shadow-lg);
		padding: 18px 20px;
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	:global(.tour-card.tour-center) {
		left: 50%;
		top: 20vh;
		transform: translateX(-50%);
	}
	:global(.tour-card.tour-bottom) {
		left: 12px;
		right: 12px;
		bottom: 12px;
		top: auto;
		width: auto;
		transform: none;
	}
	:global(.tour-title) {
		font-size: 17px;
		line-height: 24px;
		font-weight: 600;
	}
	.tour-count {
		margin: 0;
	}
	.tour-art {
		display: flex;
		flex-direction: column;
		gap: 8px;
		margin: 0;
		padding: 10px 12px;
		border-radius: var(--radius-md);
		border: 1px dashed var(--border);
		background: var(--muted);
		pointer-events: none;
		user-select: none;
	}
	.tour-art-items {
		display: flex;
		flex-wrap: wrap;
		gap: 6px 14px;
	}
	.tour-art-item {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		font-size: 12.5px;
		font-weight: 500;
		color: var(--muted-foreground);
	}
	.tour-actions {
		display: flex;
		gap: 8px;
		align-items: center;
		margin-top: 6px;
	}
	@media (prefers-reduced-motion: no-preference) {
		.tour-dim.spot {
			transition:
				top 160ms ease,
				left 160ms ease,
				width 160ms ease,
				height 160ms ease;
		}
	}
</style>
