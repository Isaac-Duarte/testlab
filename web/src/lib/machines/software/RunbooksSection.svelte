<script lang="ts">
	// Runbooks runner on the Machine → Software tab: master-detail rail on desktop (collapsing
	// to <select> on mobile), typed parameters with Run CTA placed cleanly beneath inputs,
	// and gliding stream-tabbed output (Result / Stdout / Stderr) + bundle zip download.
	import { untrack } from 'svelte';
	import { packsApi } from '#lib/api/packs.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { RunbookRunResult } from '#lib/api/types/RunbookRunResult.js';
	import type { RunbookScript } from '#lib/api/types/RunbookScript.js';
	import { attempt } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { runMachineRunbook } from '#lib/data/pack-actions.js';
	import { getSession, runbooksQuery } from '#lib/data/queries.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import { resourceScopeLabel, resourceVisibilityLabel } from '#lib/domain/roles.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import { asText, visibleParams } from './param-helpers.js';

	let {
		m,
		canAct,
		execDisabledReason
	}: {
		m: Machine;
		canAct: boolean;
		execDisabledReason: string;
	} = $props();

	const session = getSession();
	const effectiveCanAct = $derived(canAct && session.canWriteMachines);
	const allRunbooks = runbooksQuery();

	const compatibleRunbooks = $derived(
		(allRunbooks.data ?? []).filter((r) => Boolean(r.manifest.os[m.os]))
	);

	type OutputStream = 'json' | 'stdout' | 'stderr';
	let selectedRunbookId = $state('');
	let runbookParams = $state<Record<string, unknown>>({});
	let confirmOpen = $state(false);
	let running = $state(false);
	let result = $state<RunbookRunResult | null>(null);
	let outputStream = $state<OutputStream>('json');
	let error = $state<unknown>(null);

	const selectedRunbook = $derived<RunbookScript | undefined>(
		compatibleRunbooks.find((r) => r.id === selectedRunbookId) ?? compatibleRunbooks[0]
	);

	const outputOptions = $derived.by(() => {
		const opts: { value: OutputStream; label: string }[] = [];
		if (result?.result !== undefined && result?.result !== null) {
			opts.push({ value: 'json', label: 'Result' });
		}
		if (result?.stdout) opts.push({ value: 'stdout', label: 'Stdout' });
		if (result?.stderr) opts.push({ value: 'stderr', label: 'Stderr' });
		return opts;
	});

	$effect(() => {
		const first = compatibleRunbooks[0];
		if (!first) return;
		const stillValid = compatibleRunbooks.some((r) => r.id === selectedRunbookId);
		if (!selectedRunbookId || !stillValid) {
			untrack(() => selectRunbook(first.id));
		}
	});

	function selectRunbook(id: string) {
		selectedRunbookId = id;
		runbookParams = {};
		result = null;
		error = null;
		const rb = compatibleRunbooks.find((r) => r.id === id);
		for (const p of rb?.manifest.params ?? []) {
			if (p.default !== undefined) runbookParams[p.key] = p.default;
		}
	}

	function runbookOwnerName(rb: RunbookScript): string | undefined {
		if (rb.scope !== 'user') return undefined;
		return rb.owner_name ?? (rb.owner_id ? session.nameOf(rb.owner_id) : undefined);
	}

	function runbookSubtitle(rb: RunbookScript): string {
		const parts = [rb.category];
		if (rb.scope === 'user') parts.push('Personal');
		if (rb.manifest.collect_bundle) parts.push('Bundle zip');
		if (rb.manifest.safety_snapshot) parts.push('Safety snap');
		return parts.join(' · ');
	}

	async function executeRunbook() {
		const rb = selectedRunbook;
		if (!rb || running) return;
		confirmOpen = false;
		running = true;
		error = null;
		result = null;
		try {
			const job = await runMachineRunbook(m, rb.slug, rb.name, runbookParams);
			if (!job) return;
			const done = await jobs.waitFor(job.id);
			if (done.state === 'succeeded') {
				const res = await attempt(
					() => packsApi.getRunbookResult(m.id, job.id),
					'Couldn’t load runbook output'
				);
				if (res) {
					result = res;
					if (res.result !== undefined && res.result !== null) outputStream = 'json';
					else if (res.stdout) outputStream = 'stdout';
					else outputStream = 'stderr';
				}
			}
		} catch (err) {
			error = err;
		} finally {
			running = false;
		}
	}
</script>

<section class="card pad stack g-16" aria-labelledby="sw-runbooks-t">
	<div>
		<h2 id="sw-runbooks-t" class="sec-title">Runbooks</h2>
		<p class="sm muted" style="margin-top:2px">
			Run curated diagnostic or maintenance scripts inside {m.name}.
		</p>
	</div>

	{#if allRunbooks.isPending}
		<Skeleton h="64px" r="8px" />
	{:else if allRunbooks.isError}
		<ErrorNote
			error={allRunbooks.error}
			context="Couldn’t load runbooks"
			onretry={() => allRunbooks.refetch()}
		/>
	{:else if compatibleRunbooks.length === 0}
		<p class="sm muted">
			No runbooks configured for this operating system.{#if session.canWriteMachines}
				&nbsp;Add one under <a href="/software?tab=runbooks">Software → Runbooks</a>.{/if}
		</p>
	{:else}
		{#if compatibleRunbooks.length > 1}
			<div class="mobile-rail-select field">
				<label class="label" for="rb-select">Runbook</label>
				<select
					id="rb-select"
					class="input"
					value={selectedRunbook?.id ?? ''}
					onchange={(e) => selectRunbook(e.currentTarget.value)}
				>
					{#each compatibleRunbooks as rb (rb.id)}
						<option value={rb.id}>{rb.name} ({runbookSubtitle(rb)})</option>
					{/each}
				</select>
			</div>
		{/if}

		<div class:split-ws={compatibleRunbooks.length > 1}>
			{#if compatibleRunbooks.length > 1}
				<nav class="rail" aria-label="Available runbooks">
					{#each compatibleRunbooks as rb (rb.id)}
						<button
							type="button"
							class="rail-item"
							aria-current={selectedRunbook?.id === rb.id ? 'true' : undefined}
							onclick={() => selectRunbook(rb.id)}
						>
							<span>{rb.name}</span>
							<span class="rail-sub">{runbookSubtitle(rb)}</span>
						</button>
					{/each}
				</nav>
			{/if}

			{#if selectedRunbook}
				{@const rbParams = visibleParams(selectedRunbook.manifest.params, m.os)}
				<div class="stack g-14 min-0">
					<div class="stack g-4">
						<div class="row g-8">
							<span class="semi">{selectedRunbook.name}</span>
							<span class="xs muted">{selectedRunbook.category}</span>
							<span class="chip">
								{resourceScopeLabel(selectedRunbook.scope, runbookOwnerName(selectedRunbook))}
							</span>
							<span class="chip">{resourceVisibilityLabel(selectedRunbook.visibility)}</span>
							{#if selectedRunbook.manifest.safety_snapshot}
								<span class="chip">Safety snapshot</span>
							{/if}
							{#if selectedRunbook.manifest.collect_bundle}
								<span class="chip">Bundle zip</span>
							{/if}
						</div>
						{#if selectedRunbook.description}
							<p class="sm muted">{selectedRunbook.description}</p>
						{/if}
					</div>

					{#if rbParams.length > 0}
						<div class="param-grid">
							{#each rbParams as p (p.key)}
								<div class="field">
									<label class="label" for="rbp-{p.key}">
										{p.label}{#if p.required}<span class="xs err-text"> *</span>{/if}
									</label>
									{#if p.kind === 'bool'}
										<label class="check">
											<input
												id="rbp-{p.key}"
												type="checkbox"
												checked={Boolean(runbookParams[p.key] ?? p.default)}
												onchange={(e) =>
													(runbookParams = { ...runbookParams, [p.key]: e.currentTarget.checked })}
											/>
											<span class="sm">Enabled</span>
										</label>
									{:else if p.kind === 'enum' && p.values}
										<select
											id="rbp-{p.key}"
											class="input sm"
											value={asText(runbookParams[p.key] ?? p.default)}
											onchange={(e) =>
												(runbookParams = { ...runbookParams, [p.key]: e.currentTarget.value })}
										>
											<option value="">Select…</option>
											{#each p.values as v (v)}<option value={v}>{v}</option>{/each}
										</select>
									{:else if p.kind === 'int'}
										<input
											id="rbp-{p.key}"
											class="input sm num"
											type="number"
											step="1"
											value={runbookParams[p.key] !== undefined ? String(runbookParams[p.key]) : ''}
											oninput={(e) =>
												(runbookParams = {
													...runbookParams,
													[p.key]:
														e.currentTarget.value === '' ? undefined : Number(e.currentTarget.value)
												})}
										/>
									{:else}
										<input
											id="rbp-{p.key}"
											class="input sm mono"
											type="text"
											value={asText(runbookParams[p.key])}
											oninput={(e) =>
												(runbookParams = { ...runbookParams, [p.key]: e.currentTarget.value })}
										/>
									{/if}
									{#if p.help_md}
										<Markdown text={p.help_md} class="xs muted" />
									{/if}
								</div>
							{/each}
						</div>
					{/if}

					{#if effectiveCanAct}
						<div class="between">
							<span class="xs muted">
								{#if selectedRunbook.manifest.safety_snapshot}
									Takes a safety snapshot before running.
								{:else if selectedRunbook.manifest.collect_bundle}
									Captures structured output and a downloadable zip bundle.
								{:else}
									Runs inside the guest and captures output.
								{/if}
							</span>
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={!!execDisabledReason || running}
								title={execDisabledReason || undefined}
								onclick={() => {
									if (selectedRunbook?.manifest.confirm) confirmOpen = true;
									else void executeRunbook();
								}}
							>
								<Icon name="play" size={14} />{running ? 'Running…' : `Run on ${m.name}`}
							</button>
						</div>
					{/if}

					{#if error}
						<ErrorNote {error} context="Runbook execution failed" />
					{/if}

					{#if result}
						<div class="result-box stack g-10">
							<div class="between">
								<div class="row g-8">
									{#if outputOptions.length > 1}
										<Segmented
											bind:value={outputStream}
											options={outputOptions}
											label="Runbook output stream"
										/>
									{:else}
										<span class="semi sm">Runbook output</span>
									{/if}
									<StatusBadge
										look={{
											tone: result.exit_code === 0 ? 'run' : 'busy',
											shape: result.exit_code === 0 ? 'circle' : 'triangle',
											label: `exit ${result.exit_code}`
										}}
										dense
									/>
									{#if result.truncated}
										<span class="chip">Truncated</span>
									{/if}
								</div>
								{#if result.bundle_url}
									<a
										class="btn btn-sec btn-sm"
										href={packsApi.runbookBundleUrl(m.id, result.job_id)}
										download
									>
										<Icon name="download" size={14} />Download bundle
										{#if result.bundle_size_bytes}
											({fileSize(result.bundle_size_bytes)})
										{/if}
									</a>
								{/if}
							</div>

							{#if outputStream === 'json' && result.result !== undefined && result.result !== null}
								<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
								<pre
									class="out-pre"
									tabindex="0"
									role="region"
									aria-label="Structured result">{JSON.stringify(result.result, null, 2)}</pre>
							{:else if outputStream === 'stdout' && result.stdout}
								<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
								<pre
									class="out-pre"
									tabindex="0"
									role="region"
									aria-label="Standard output">{result.stdout}</pre>
							{:else if outputStream === 'stderr' && result.stderr}
								<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
								<pre
									class="out-pre err-out"
									tabindex="0"
									role="region"
									aria-label="Standard error">{result.stderr}</pre>
							{:else}
								<p class="xs muted">No output captured on this stream.</p>
							{/if}
						</div>
					{/if}
				</div>
			{/if}
		</div>
	{/if}
</section>

<Dialog
	bind:open={confirmOpen}
	alert
	title={selectedRunbook ? `Run “${selectedRunbook.name}” on ${m.name}?` : 'Run runbook?'}
	description={selectedRunbook?.manifest.safety_snapshot
		? 'Takes a safety snapshot automatically before executing the script.'
		: 'Executes inside the running guest.'}
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (confirmOpen = false)}>Cancel</button>
		<button type="button" class="btn btn-pri" onclick={() => void executeRunbook()}>Run now</button>
	{/snippet}
</Dialog>

<style>
	.split-ws {
		display: grid;
		grid-template-columns: 204px minmax(0, 1fr);
		gap: 16px;
		align-items: start;
	}
	.rail {
		display: flex;
		flex-direction: column;
		gap: 3px;
		padding: 6px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--background);
	}
	.rail-item {
		position: relative;
		appearance: none;
		border: 1px solid transparent;
		background: transparent;
		color: var(--muted-foreground);
		text-align: left;
		padding: 8px 10px 8px 13px;
		border-radius: var(--radius-sm);
		cursor: pointer;
		display: flex;
		flex-direction: column;
		gap: 2px;
		font: 500 13px/1.25 var(--font-sans);
		transition:
			background var(--duration-fast) var(--ease-standard),
			color var(--duration-fast) var(--ease-standard);
	}
	.rail-item::before {
		content: '';
		position: absolute;
		left: 2px;
		top: 8px;
		bottom: 8px;
		width: 2.5px;
		border-radius: 9999px;
		background: var(--primary);
		opacity: 0;
		transition: opacity 120ms var(--ease-standard);
	}
	.rail-item:hover:not([aria-current='true']) {
		background: var(--hover);
		color: var(--foreground);
	}
	.rail-item[aria-current='true'] {
		background: var(--secondary);
		border-color: var(--border);
		color: var(--foreground);
		font-weight: 600;
	}
	.rail-item[aria-current='true']::before {
		opacity: 1;
	}
	.rail-sub {
		font-size: 11.5px;
		font-weight: 400;
		color: var(--muted-foreground);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.mobile-rail-select {
		display: none;
	}
	@media (max-width: 720px) {
		.split-ws {
			grid-template-columns: 1fr;
		}
		.rail {
			display: none;
		}
		.mobile-rail-select {
			display: flex;
		}
	}
	.param-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(200px, 100%), 1fr));
		gap: 12px;
	}
	.result-box {
		padding: 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.out-pre {
		margin: 0;
		padding: 10px 12px;
		border-radius: var(--radius-sm);
		background: var(--card);
		border: 1px solid var(--border);
		font: 12.5px/1.45 var(--font-mono);
		overflow-x: auto;
		max-height: 280px;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.err-out {
		color: var(--status-error-text);
	}
	@media (prefers-reduced-motion: reduce) {
		.rail-item,
		.rail-item::before {
			transition: none;
		}
	}
</style>
