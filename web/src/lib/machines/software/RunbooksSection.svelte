<script lang="ts">
	// Runbooks runner section on the Machine → Software tab: pick a curated script, fill typed
	// parameters, confirm when required, run, inspect structured JSON/stdout/stderr, and download
	// any diagnostic bundle zip.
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
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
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
	const allRunbooks = runbooksQuery();

	const compatibleRunbooks = $derived(
		(allRunbooks.data ?? []).filter((r) => Boolean(r.manifest.os[m.os]))
	);

	let selectedRunbookId = $state('');
	let runbookParams = $state<Record<string, unknown>>({});
	let confirmOpen = $state(false);
	let running = $state(false);
	let result = $state<RunbookRunResult | null>(null);
	let error = $state<unknown>(null);

	const selectedRunbook = $derived<RunbookScript | undefined>(
		compatibleRunbooks.find((r) => r.id === selectedRunbookId) ?? compatibleRunbooks[0]
	);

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
				if (res) result = res;
			}
		} catch (err) {
			error = err;
		} finally {
			running = false;
		}
	}
</script>

<section class="card pad stack g-16" aria-labelledby="sw-runbooks-t">
	<div class="between">
		<div>
			<h2 id="sw-runbooks-t" class="sec-title">Runbooks</h2>
			<p class="sm muted" style="margin-top:2px">
				Run curated diagnostic or maintenance scripts inside {m.name}.
			</p>
		</div>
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
			No runbooks configured for this operating system.{#if session.isAdmin}
				Add one under <a href="/admin/software?tab=runbooks">Software → Runbooks</a>.{/if}
		</p>
	{:else}
		<div class="stack g-14">
			<div class="runbook-pick">
				<div class="field" style="flex:1 1 240px">
					<label class="label" for="rb-select">Runbook</label>
					<select
						id="rb-select"
						class="input"
						value={selectedRunbook?.id ?? ''}
						onchange={(e) => selectRunbook(e.currentTarget.value)}
					>
						{#each compatibleRunbooks as rb (rb.id)}
							<option value={rb.id}>{rb.name} ({rb.category})</option>
						{/each}
					</select>
				</div>
				{#if canAct && selectedRunbook}
					<button
						type="button"
						class="btn btn-sec"
						style="align-self:flex-end"
						disabled={!!execDisabledReason || running}
						onclick={() => {
							if (selectedRunbook?.manifest.confirm) confirmOpen = true;
							else void executeRunbook();
						}}
					>
						<Icon name="play" size={14} />{running ? 'Running…' : 'Run'}
					</button>
				{/if}
			</div>

			{#if selectedRunbook}
				{#if selectedRunbook.description}
					<p class="sm muted">{selectedRunbook.description}</p>
				{/if}
				{@const rbParams = visibleParams(selectedRunbook.manifest.params, m.os)}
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
							</div>
						{/each}
					</div>
				{/if}
			{/if}

			{#if error}
				<ErrorNote {error} context="Runbook execution failed" />
			{/if}

			{#if result}
				<div class="result-box stack g-10">
					<div class="between">
						<div class="row g-8">
							<span class="semi">Runbook result</span>
							<span class="chip {result.exit_code === 0 ? 'ok' : 'warn'} mono">
								exit {result.exit_code}
							</span>
							{#if result.truncated}
								<span class="chip warn">Truncated</span>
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
					{#if result.result !== undefined && result.result !== null}
						<div class="stack g-4">
							<span class="xs muted">Structured result</span>
							<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
							<pre
								class="out-pre"
								tabindex="0"
								role="region"
								aria-label="Structured result">{JSON.stringify(result.result, null, 2)}</pre>
						</div>
					{/if}
					{#if result.stdout}
						<div class="stack g-4">
							<span class="xs muted">Standard output</span>
							<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
							<pre
								class="out-pre"
								tabindex="0"
								role="region"
								aria-label="Standard output">{result.stdout}</pre>
						</div>
					{/if}
					{#if result.stderr}
						<div class="stack g-4">
							<span class="xs err-text">Standard error</span>
							<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
							<pre
								class="out-pre"
								tabindex="0"
								role="region"
								aria-label="Standard error">{result.stderr}</pre>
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
	.runbook-pick {
		display: flex;
		gap: 12px;
		flex-wrap: wrap;
		align-items: flex-end;
	}
	.param-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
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
</style>
