<script lang="ts">
	// New machine wizard: orchestrates the 4 configuration steps (plus creation progress)
	// and live summary sidebar using colocated MachineWizard state.
	import { untrack } from 'svelte';
	import { getSession } from '#lib/data/queries.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Stepper from '#lib/ui/Stepper.svelte';
	import CreatingStep from './CreatingStep.svelte';
	import ReviewStep from './ReviewStep.svelte';
	import SizeStep from './SizeStep.svelte';
	import SoftwareStep from './SoftwareStep.svelte';
	import SummarySidebar from './SummarySidebar.svelte';
	import SystemStep from './SystemStep.svelte';
	import { BATCH_MAX, MachineWizard } from './wizard.svelte.js';

	const session = getSession();
	const w = new MachineWizard();

	let prevStep = untrack(() => w.step);
	let stepDir = $state<'forward' | 'back' | 'none'>('none');
	$effect.pre(() => {
		const cur = w.step;
		if (cur !== prevStep) {
			stepDir = cur > prevStep ? 'forward' : 'back';
			prevStep = cur;
		}
	});
</script>

<svelte:head><title>New machine · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/">Machines</a><span aria-hidden="true">/</span><span aria-current="page">
					New machine
				</span>
			</nav>
			<h1 class="page-title">New machine</h1>
			<p class="lead">
				{w.step === 5
					? w.ready
						? 'It’s ready to use.'
						: 'It’s on its way.'
					: 'Nothing is created until you press Create machine.'}
			</p>
		</div>
		{#if w.step < 5}<a class="btn btn-gh" href="/">Cancel</a>{/if}
	</div>

	{#if w.step < 5}
		<Stepper steps={w.steps} current={w.step} ongo={w.go} />

		<div class="split">
			<section class="card grow stack wizard-panel g-20" aria-labelledby="wizard-step">
				{#key w.step}
					<div class="stack g-20 wizard-step-stage" data-dir={stepDir}>
						{#if w.step === 1}
							<SystemStep
								bind:osId={w.osId}
								bind:basePick={w.basePick}
								os={w.os}
								osGroups={w.osGroups}
								bases={w.bases}
								loading={!w.cat.data}
								error={w.cat.isError ? w.cat.error : null}
								isAdmin={session.isAdmin}
								nameOf={(id: string | null | undefined, fb?: string) => session.nameOf(id, fb)}
								onretry={() => void w.cat.refetch()}
							/>
						{:else if w.step === 2}
							<SizeStep
								bind:preset={w.preset}
								bind:custom={w.custom}
								bind:advOpen={w.advOpen}
								bind:netChoice={w.netChoice}
								bind:netGroup={w.netGroup}
								bind:netShaping={w.netShaping}
								bind:expiry={w.expiry}
								bind:expiryCustom={w.expiryCustom}
								bind:nodeId={w.nodeId}
								nodeOptions={w.nodeOptions}
								os={w.os}
								presetCosts={w.presetCosts}
								cost={w.cost}
								capacity={w.cap.data}
								capacityError={w.cap.isError ? w.cap.error : null}
								onretryCapacity={() => void w.cap.refetch()}
								netOptions={w.netOpts.data}
								netText={w.netText}
								customProblem={w.customProblem}
								minimum={w.minimum}
								expiryDays={w.expiryDays}
								expiryProblem={w.expiryProblem}
								keptText={w.keptText}
							/>
						{:else if w.step === 3}
							<SoftwareStep
								os={w.os}
								base={w.base}
								availablePacks={w.availablePacks}
								profiles={w.packProfiles.data ?? []}
								selected={w.selectedPacks}
								ontogglePack={w.togglePack}
								onsetProfile={w.setPackProfile}
								bind:cleanSnap={w.cleanSnap}
								loading={w.packs.isPending}
								error={w.packs.isError ? w.packs.error : null}
								onretry={() => void w.packs.refetch()}
							/>
						{:else if w.step === 4}
							<ReviewStep
								finalName={w.finalName}
								bind:nameTouched={w.nameTouched}
								bind:name={w.name}
								nameCheck={w.nameCheck}
								bind:count={w.count}
								batchMax={BATCH_MAX}
								n={w.n}
								countProblem={w.countProblem}
								os={w.os}
								base={w.base}
								resources={w.resources}
								diskGib={w.diskGib}
								netChoice={w.netChoice}
								netText={w.netText}
								expiryDays={w.expiryDays}
								keptText={w.keptText}
								nodeLabel={w.selectedNode?.name ?? 'Automatic placement'}
								softwareSummary={w.softwareSummary}
								hasSelectedPacks={w.selectedPacks.length > 0}
								cleanSnap={w.cleanSnap}
								said={w.said}
								cost={w.cost}
								fitCount={w.fitCount}
								submitError={w.submitError}
								ongo={w.go}
								onsubmit={w.submit}
							/>
						{/if}
					</div>
				{/key}

				<div class="sticky-foot between">
					{#if w.step > 1}
						<button type="button" class="btn btn-gh" onclick={() => w.go(w.step - 1)}>
							<Icon name="chevronLeft" />Back
						</button>
					{:else}
						<span class="sm muted">Step 1 of 4</span>
					{/if}
					{#if w.step < 4}
						<button
							type="button"
							class="btn btn-pri"
							disabled={!w.canNext}
							onclick={() => w.go(w.step + 1)}
						>
							Next: {w.steps[w.step]?.label.toLowerCase() ?? ''}<Icon name="chevronRight" />
						</button>
					{:else}
						<button
							type="button"
							class="btn btn-pri btn-lg"
							disabled={!w.canNext}
							onclick={w.submit}
						>
							{w.submitting ? 'Creating…' : w.n > 1 ? `Create ${w.n} machines` : 'Create machine'}
						</button>
					{/if}
				</div>
			</section>

			<SummarySidebar
				n={w.n}
				names={w.names}
				finalName={w.finalName}
				os={w.os}
				base={w.base}
				resources={w.resources}
				diskGib={w.diskGib}
				softwareLabel={w.softwareSidebarLabel}
				nodeLabel={w.selectedNode?.name ?? 'Auto'}
				ram={w.ram}
				capacityPending={w.cap.isPending}
				cost={w.cost}
			/>
		</div>
	{:else if w.created}
		<div class="creating-stage">
			<CreatingStep
				machine={w.created.machine}
				os={w.os}
				job={w.job}
				plan={w.plan}
				createPct={w.createPct}
				createAt={w.createAt}
				ready={w.ready}
				creatorName={session.me.display_name}
				onbackToReview={() => w.go(4)}
				onagain={w.again}
			/>
		</div>
	{/if}
</div>

<style>
	.page-title {
		margin-top: 6px;
	}
	.wizard-panel {
		padding: 24px;
	}
	.wizard-step-stage {
		min-width: 0;
	}
	.wizard-step-stage[data-dir='forward'] {
		animation: step-enter-fwd 220ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) backwards;
	}
	.wizard-step-stage[data-dir='back'] {
		animation: step-enter-back 220ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) backwards;
	}
	.creating-stage {
		animation: creating-enter 280ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) backwards;
	}
	@keyframes step-enter-fwd {
		from {
			opacity: 0;
			transform: translateX(14px);
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	@keyframes step-enter-back {
		from {
			opacity: 0;
			transform: translateX(-14px);
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	@keyframes creating-enter {
		from {
			opacity: 0;
			transform: translateY(10px);
		}
		to {
			opacity: 1;
			transform: none;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.wizard-step-stage[data-dir='forward'],
		.wizard-step-stage[data-dir='back'],
		.creating-stage {
			animation: none;
		}
	}
</style>
