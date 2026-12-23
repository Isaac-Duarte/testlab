<script lang="ts">
	// New machine wizard: orchestrates the 4 configuration steps (plus creation progress)
	// and live summary sidebar using colocated MachineWizard state.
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

	{#if !session.canWriteMachines}
		<div class="card pad stack g-12" role="status">
			<h2 class="sec-title">Read-only access</h2>
			<p class="sm muted">
				Your Viewer account can inspect machines and watch consoles, but can’t create new machines.
				Ask an admin to upgrade your role if you need to create machines.
			</p>
			<div>
				<a class="btn btn-sec" href="/">Back to machines</a>
			</div>
		</div>
	{:else if w.step < 5}
		<Stepper steps={w.steps} current={w.stepperCurrent} ongo={w.goStepper} />

		<div class="split">
			<section class="card grow stack wizard-panel g-20" aria-labelledby="wizard-step">
				{#key w.step}
					<div class="stack g-20 wizard-step-stage">
						{#if w.step === 1}
							<SystemStep
								sourceMode={w.sourceMode}
								onsetSourceMode={w.setSourceMode}
								bind:osId={w.osId}
								bind:basePick={w.basePick}
								bind:isoId={w.isoId}
								bind:diskBus={w.diskBus}
								bind:secureBoot={w.secureBoot}
								bind:tpm={w.tpm}
								bind:attachVirtioWin={w.attachVirtioWin}
								bind:hwOpen={w.hwOpen}
								os={w.os}
								osGroups={w.osGroups}
								bases={w.bases}
								allCustomBases={w.readyCustomBases}
								bootableIsos={w.bootableIsos}
								selectedIso={w.selectedIso}
								virtioWinReady={w.virtioWinReady}
								isoHardwareSummary={w.isoHardwareSummary}
								loading={!w.cat.data}
								error={w.cat.isError ? w.cat.error : null}
								isAdmin={session.canManageInfra}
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
								bind:thermalPreset={w.thermalPreset}
								bind:batteryPreset={w.batteryPreset}
								bind:wifi={w.wifi}
								bind:expiry={w.expiry}
								bind:expiryCustom={w.expiryCustom}
								bind:nodeId={w.nodeId}
								nodeOptions={w.nodeOptions}
								previewNode={w.previewNode}
								nodeLabels={w.nodeLabels}
								inheritedNodeLabels={w.inheritedNodeLabels}
								availableNodeLabels={w.availableNodeLabels}
								ontoggleNodeLabel={w.toggleNodeLabel}
								onaddNodeLabels={w.addNodeLabelsFromInput}
								os={w.os}
								presetCosts={w.presetCosts}
								cost={w.cost}
								capacity={w.cap.data}
								capacityError={w.cap.isError ? w.cap.error : null}
								onretryCapacity={() => void w.cap.refetch()}
								netOptions={w.netOpts.data}
								wifiOptions={w.effectiveWifiOptions}
								wifiProblem={w.wifiProblem}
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
								bind:tagsRaw={w.tagsRaw}
								parsedTags={w.parsedTags}
								tagsProblem={w.tagsProblem}
								bind:visibility={w.visibility}
								bind:groupId={w.groupId}
								availableGroups={w.availableGroups}
								visibilityProblem={w.visibilityProblem}
								effectiveNodeLabels={w.effectiveNodeLabels}
								os={w.os}
								base={w.base}
								isIsoBoot={w.isIsoBoot}
								selectedIso={w.selectedIso}
								isoHardwareSummary={w.isoHardwareSummary}
								resources={w.resources}
								diskGib={w.diskGib}
								netChoice={w.netChoice}
								netText={w.netText}
								thermalPreset={w.thermalPreset}
								batteryPreset={w.batteryPreset}
								wifi={w.wifi}
								wifiProblem={w.wifiProblem}
								expiryDays={w.expiryDays}
								keptText={w.keptText}
								nodeLabel={w.nodeReviewLabel}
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
						<button type="button" class="btn btn-gh" onclick={w.prevStep}>
							<Icon name="chevronLeft" />Back
						</button>
					{:else}
						<span class="sm muted">Step 1 of {w.steps.length}</span>
					{/if}
					{#if w.step < 4}
						<button type="button" class="btn btn-pri" disabled={!w.canNext} onclick={w.nextStep}>
							Next: {w.nextStepLabel}<Icon name="chevronRight" />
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
				isIsoBoot={w.isIsoBoot}
				resources={w.resources}
				diskGib={w.diskGib}
				softwareLabel={w.softwareSidebarLabel}
				nodeLabel={w.nodeSidebarLabel}
				previewNode={w.previewNode}
				targetNodeDisk={w.targetNodeDisk}
				visibilityLabel={w.visibilitySummary}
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
				isIsoBoot={w.isIsoBoot}
				isoName={w.selectedIso?.image.name ?? ''}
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
		animation: tl-fade-in 120ms var(--ease-enter) both;
	}
	.creating-stage {
		animation: tl-fade-in 120ms var(--ease-enter) both;
	}
	@media (prefers-reduced-motion: reduce) {
		.wizard-step-stage,
		.creating-stage {
			animation: none;
		}
	}
</style>
