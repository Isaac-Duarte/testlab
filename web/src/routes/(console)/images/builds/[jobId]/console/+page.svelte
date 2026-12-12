<script lang="ts">
	// Live screen for a golden-image build (`BuildGolden`). Always dark; read-only by default
	// so stray keys cannot cancel Windows Setup, with explicit opt-in interactive control.
	import { createQuery } from '@tanstack/svelte-query';
	import { onMount, untrack } from 'svelte';
	import { page } from '$app/state';
	import { api } from '#lib/api/client.js';
	import type { Job } from '#lib/api/types/Job.js';
	import { MAX_RECONNECTS } from '#lib/console/rules.js';
	import { ConsoleSession } from '#lib/console/session.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { catalogQuery, imagesQuery, meQuery } from '#lib/data/queries.svelte.js';
	import { isActiveJob } from '#lib/domain/status.js';
	import { buildEndedState, buildStepSummary, type BuildEndedState } from './build-console.js';
	import BuildConsoleOverlay from './BuildConsoleOverlay.svelte';
	import BuildConsoleToolbar from './BuildConsoleToolbar.svelte';

	const jobId = $derived(page.params.jobId ?? '');
	const me = meQuery();
	const isAdmin = $derived(me.data?.role === 'admin');
	const cat = catalogQuery();
	const imgs = imagesQuery();

	// Poll the build job directly so live step/progress and completion work even in a new tab.
	const polledJob = createQuery(() => ({
		queryKey: ['build-console-job', jobId],
		queryFn: ({ signal }) => api.job(jobId, signal),
		enabled: !!jobId && isAdmin,
		refetchInterval: (q) => {
			const data = q.state.data;
			if (!data) return 3000;
			return isActiveJob(data) ? 3000 : false;
		}
	}));

	const job: Job | undefined = $derived.by(() => {
		const liveJob = jobId ? jobs.byId[jobId] : undefined;
		const fetched = polledJob.data;
		if (!liveJob) return fetched;
		if (!fetched) return liveJob;
		return liveJob.updated_at >= fetched.updated_at ? liveJob : fetched;
	});

	const notBuildJob = $derived(!!job && job.kind !== 'build_golden');

	const buildTitle = $derived.by(() => {
		const img = imgs.data?.find((i) => i.job_id === jobId);
		if (img) {
			const os = cat.data?.os.find((o) => o.id === img.catalog_id);
			if (os) return `${os.name} base image`;
			if (img.name) return img.name;
		}
		if (job?.message) return job.message;
		return 'Base image build';
	});

	const buildEnded: BuildEndedState | null = $derived(buildEndedState(job));

	const pct = $derived(
		job?.progress !== null && job?.progress !== undefined ? Math.round(job.progress * 100) : null
	);

	const stepSummary = $derived(buildStepSummary(job));

	const progressText = $derived.by(() => {
		if (!job || job.kind !== 'build_golden') return '';
		const label = job.step_label || job.message;
		if (pct !== null && isActiveJob(job)) return label ? `${label} · ${pct}%` : `${pct}%`;
		return label;
	});

	let host = $state<HTMLDivElement>();
	let session = $state.raw<ConsoleSession | null>(null);
	let fullscreen = $state(false);

	// Mount once the stage container, admin check, and active build job are ready.
	// Keep the session mounted when `buildEnded` flips truthy so the second effect can run
	// `stopForBuildEnded` cleanly instead of racing teardown.
	const canMountSession = $derived(!!host && !!jobId && isAdmin && !!job && !notBuildJob);

	$effect(() => {
		if (!canMountSession) return;
		if (untrack(() => !!buildEnded)) return;
		const el = host!;
		const id = jobId;
		const stop = untrack(() => {
			const s = new ConsoleSession(id, buildTitle, undefined, undefined, {
				readOnly: true,
				record: false,
				opener: (req) => api.openBuildConsole(id, req),
				retryConflict: () => !buildEnded && !notBuildJob
			});
			session = s;
			return s.mount(el);
		});
		return () => {
			stop();
			session = null;
		};
	});

	// Stop retrying and disconnect cleanly as soon as the build shuts down its VM or finishes.
	$effect(() => {
		const s = session;
		const ended = buildEnded;
		if (!s || !ended) return;
		untrack(() => s.stopForBuildEnded(ended.title, ended.hint));
	});

	onMount(() => {
		const syncFullscreen = () => (fullscreen = !!document.fullscreenElement);
		document.addEventListener('fullscreenchange', syncFullscreen);
		return () => document.removeEventListener('fullscreenchange', syncFullscreen);
	});

	const phase = $derived(session?.phase ?? (buildEnded ? 'failed' : 'requesting'));
	const maxAttempts = $derived(session?.maxAttempts ?? MAX_RECONNECTS);
	const statusText = $derived(
		buildEnded
			? buildEnded.kind === 'saving'
				? 'Saving image'
				: buildEnded.kind === 'succeeded'
					? 'Finished'
					: buildEnded.kind === 'cancelled'
						? 'Cancelled'
						: 'Failed'
			: phase === 'connected'
				? 'Connected'
				: phase === 'reconnecting'
					? session?.waitingForBoot
						? `Waiting… (${session?.attempt ?? 1}/${maxAttempts})`
						: `Reconnecting… (${session?.attempt ?? 1}/${maxAttempts})`
					: phase === 'requesting' || phase === 'connecting'
						? 'Connecting…'
						: 'Disconnected'
	);

	function toggleFullscreen() {
		if (document.fullscreenElement) void document.exitFullscreen();
		else void document.documentElement.requestFullscreen?.();
	}
</script>

<svelte:head>
	<title>{buildTitle} screen · Testlab</title>
</svelte:head>

<div class="console">
	<BuildConsoleToolbar
		{jobId}
		{buildTitle}
		{progressText}
		{statusText}
		{phase}
		live={!!session?.live}
		fit={session?.fit ?? true}
		readOnly={session?.readOnly ?? true}
		buildEnded={!!buildEnded}
		{fullscreen}
		onsetReadOnly={(ro: boolean) => session?.setReadOnly(ro)}
		onctrlAltDel={() => session?.ctrlAltDel()}
		ontoggleFit={() => session?.toggleFit()}
		ontoggleFullscreen={toggleFullscreen}
		ondisconnect={() => session?.disconnect()}
		onreconnect={() => session?.reconnect()}
	/>

	<main class="stage" id="main">
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div
			class="screen"
			bind:this={host}
			tabindex={phase === 'connected' ? 0 : -1}
			role="application"
			aria-label={session?.readOnly !== false
				? `Read-only build screen of ${buildTitle}. Input is disabled.`
				: `Interactive build screen of ${buildTitle}. Keys you press go to the build machine.`}
			class:dim={phase !== 'connected' || !!buildEnded}
		></div>

		<BuildConsoleOverlay
			{jobId}
			{buildTitle}
			{job}
			jobError={polledJob.isError ? polledJob.error : null}
			{isAdmin}
			{notBuildJob}
			{buildEnded}
			{stepSummary}
			{phase}
			attempt={session?.attempt ?? 1}
			{maxAttempts}
			waitingForBoot={session?.waitingForBoot ?? false}
			conflictMessage={session?.conflictMessage ?? ''}
			protocol={session?.protocol ?? null}
			problem={session?.problem ?? null}
			lostReason={session?.lostReason ?? ''}
			idleMessage={session?.idleMessage ?? ''}
			onreconnect={() => session?.reconnect()}
			onretryNow={() => session?.retryNow()}
			oncancel={() => session?.disconnect()}
			onretryJob={() => void polledJob.refetch()}
		/>
	</main>
</div>

<style>
	.console {
		--hover: rgb(255 255 255 / 0.08);
		--ring: var(--console-ring);
		--foreground: var(--console-foreground);
		height: 100vh;
		height: 100dvh;
		display: flex;
		flex-direction: column;
		background: var(--console-background);
		color: var(--console-foreground);
		overflow: hidden;
	}
	.stage {
		flex: 1;
		position: relative;
		min-height: 0;
		overflow: hidden;
	}
	.screen {
		position: absolute;
		inset: 0;
		display: flex;
		align-items: center;
		justify-content: center;
		outline: none;
		overflow: auto;
		transition: opacity var(--duration-slow) var(--ease-standard);
	}
	.screen.dim {
		opacity: 0.35;
	}
	.screen:focus-visible {
		box-shadow: inset 0 0 0 2px var(--ring);
	}
</style>
