<script lang="ts">
	// Help: quick start, every machine button in plain words, who the admins are (plus the
	// admin-written team contact), and a FAQ. Everything else is static.
	// Short in-app answers; each links to the full page in the docs (/docs/). The
	// first-login tour restarts from here.
	import {
		capacityQuery,
		getSession,
		lifecycleQuery,
		usersQuery
	} from '#lib/data/queries.svelte.js';
	import { SHARE_HELP } from '#lib/domain/sharing.js';
	import SettingText from '#lib/ui/SettingText.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import { docsUrl, type DocPage } from '#lib/domain/docs.js';
	import { tour } from '#lib/data/tour.svelte.js';
	import { gb, initials } from '#lib/domain/format.js';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const users = usersQuery();
	const cap = capacityQuery();
	const lifecycle = lifecycleQuery();
	let q = $state('');

	type Safety = 'ok' | 'mid' | 'care';
	const BUTTONS: {
		label: string;
		kind: 'pri' | 'sec' | 'red';
		what: string;
		safe: string;
		s: Safety;
	}[] = [
		{
			label: 'Open desktop',
			kind: 'pri',
			what: 'Shows the machine’s screen in this tab. Closing the tab leaves it running.',
			safe: 'Always safe',
			s: 'ok'
		},
		{
			label: 'Open terminal',
			kind: 'pri',
			what: 'A browser terminal for machines without a desktop, like Ubuntu Server.',
			safe: 'Always safe',
			s: 'ok'
		},
		{
			label: 'Start',
			kind: 'pri',
			what: 'Starts a stopped machine, or resumes a hibernated one. Needs free RAM on the host and in your quota.',
			safe: 'Safe',
			s: 'ok'
		},
		{
			label: 'Hibernate',
			kind: 'sec',
			what: 'Saves memory to disk and powers off. Uses no RAM while hibernated; Resume restores open windows and syncs the guest clock.',
			safe: 'Safe. Resume any time.',
			s: 'ok'
		},
		{
			label: 'Stop',
			kind: 'sec',
			what: 'Clean shutdown. Disk and snapshots are kept; uses no RAM while stopped.',
			safe: 'Safe. Start it again any time.',
			s: 'ok'
		},
		{
			label: 'Force stop',
			kind: 'sec',
			what: 'Pulls the plug. For when Stop hangs; unsaved work is lost.',
			safe: 'Use with care',
			s: 'mid'
		},
		{
			label: 'Take snapshot',
			kind: 'sec',
			what: 'Saves disk and memory as they are now, so you can return to this point.',
			safe: 'Always safe',
			s: 'ok'
		},
		{
			label: 'Go back to this',
			kind: 'sec',
			what: 'Returns the machine to a snapshot. Later changes are lost unless you snapshot first (offered in the dialog).',
			safe: 'Undo by snapshotting first',
			s: 'mid'
		},
		{
			label: 'Reset to clean',
			kind: 'sec',
			what: 'Returns to clean: the machine right after setup, before later software installs and changes. Other snapshots are kept.',
			safe: 'Undo by snapshotting first',
			s: 'mid'
		},
		{
			label: 'Make base image',
			kind: 'sec',
			what: 'Windows and Linux. Generalizes the machine (sysprep on Windows, cloud-init on Linux) and saves it as a base image anyone can create machines from, with its apps, files and settings. About 3 minutes on Linux, 15 minutes on Windows; the machine is then put back as it was.',
			safe: 'Safe. The machine comes back unchanged',
			s: 'ok'
		},
		{
			label: 'Share',
			kind: 'sec',
			what: `${SHARE_HELP} Deleting, going back to a snapshot and unsharing stay with you and admins.`,
			safe: 'Turn it off any time',
			s: 'ok'
		},
		{
			label: 'Delete machine',
			kind: 'red',
			what: 'Permanently removes the machine, its disk and snapshots. Requires typing its name.',
			safe: 'Can’t be undone',
			s: 'care'
		}
	];

	const FAQ = $derived.by(() => {
		const c = cap.data;
		const ramAnswer = c
			? `The host has ${gb(c.memory_total_mib)}, of which ${gb(c.memory_reserved_mib)} is held back for other services, leaving ${gb(c.memory_total_mib - c.memory_reserved_mib)} for machines. The bar on Machines shows current use.`
			: 'Part of the host’s RAM is held back for other services; the rest is for machines. The bar on Machines shows current use.';
		const h = lifecycle.data?.idle_stop_hours;
		const idleVerb = lifecycle.data?.idle_action === 'stop' ? 'stop' : 'hibernate';
		const idleAnswer =
			h === 0
				? 'Idle machines aren’t hibernated or stopped on this host right now. Check the Activity tab for who stopped it.'
				: idleVerb === 'hibernate'
					? `Running machines hibernate after ${h ?? 'a few'} h without use (no console open, no job, no action and low CPU) to free RAM while keeping open sessions. Resume restores the session and syncs the guest clock; unsupported nodes or low disk space fall back to stop. The card warns an hour before. For long tests, turn on Keep running on the machine page.`
					: `Running machines stop after ${h ?? 'a few'} h without use (no console open, no job, no action and low CPU) to free RAM for others. The card warns an hour before. For long tests, turn on Keep running on the machine page.`;
		const faq: { q: string; a: string; doc: DocPage; about: string }[] = [
			{
				q: 'Why can’t I start my machine?',
				a: 'The host is short of RAM, or you’ve hit your quota; the error says which. Quotas count running machines only, so stop one you aren’t using, pick a smaller size, or ask an admin for more.',
				doc: 'sizes',
				about: 'sizes and quotas'
			},
			{ q: 'How much RAM is there?', a: ramAnswer, doc: 'capacity', about: 'host capacity' },
			{
				q: 'Who can see and use my machines?',
				a: 'Everyone can see every machine and its activity. Only you and admins can open, start or stop yours, unless you share it; then anyone can open and use it. Deleting, going back to a snapshot and sharing stay with you and admins. Shared machines still count against your quota.',
				doc: 'sharing',
				about: 'sharing'
			},
			{
				q: 'Snapshot or reset to clean?',
				a: 'A snapshot is a point you chose to save. Clean is the snapshot taken right after setup, before later software installs and changes; Reset to clean returns to it.',
				doc: 'snapshots',
				about: 'snapshots'
			},
			{
				q: 'How do software packs and runbooks work?',
				a: 'Select software packs when creating a machine or later on its Software tab. Automatic packs take a before-<pack> safety snapshot first; guided packs provide persistent Markdown checklists. Standalone runbooks run diagnostic or maintenance scripts inside running machines.',
				doc: 'packsInstall',
				about: 'software packs'
			},
			{
				q: 'What happens when a machine deletes itself?',
				a: 'On its date, it and its snapshots are deleted. From a day before, its card says “Deletes itself tomorrow”. The owner or an admin can change or clear the date on the machine page (or with labctl extend). Machines without a date are kept until someone deletes them.',
				doc: 'lifecycle',
				about: 'automatic deletion'
			},
			{
				q: 'Why did my machine hibernate or stop?',
				a: idleAnswer,
				doc: 'lifecycle',
				about: 'idle hibernation and stop'
			},
			{
				q: 'Why can’t I open a machine’s screen?',
				a: 'It must be running. If the console says the display type isn’t supported, ask an admin to switch it.',
				doc: 'console',
				about: 'the console'
			}
		];
		return faq;
	});

	const needle = $derived(q.trim().toLowerCase());
	const buttons = $derived(
		BUTTONS.filter((b) => !needle || `${b.label} ${b.what}`.toLowerCase().includes(needle))
	);
	const faq = $derived(
		FAQ.filter((f) => !needle || `${f.q} ${f.a}`.toLowerCase().includes(needle))
	);
	const admins = $derived((users.data ?? []).filter((u) => u.role === 'admin'));
	const lbl = { pri: 'var(--primary)', sec: 'var(--muted-foreground)', red: 'var(--status-error)' };
	const safeColor = {
		ok: 'var(--status-running-text)',
		mid: 'var(--status-busy-text)',
		care: 'var(--status-error-text)'
	};
</script>

<svelte:head><title>Help · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Help</h1>
			<p class="lead">Testlab in five minutes. Admins are listed below.</p>
			<div class="row" style="gap:8px;margin-top:12px;flex-wrap:wrap">
				<a class="btn btn-sec btn-sm" href={docsUrl('home')} data-sveltekit-reload>
					<Icon name="external" />Open the docs
				</a>
				<button type="button" class="btn btn-gh btn-sm" onclick={() => tour.start()}>
					<Icon name="restart" />Take the tour again
				</button>
			</div>
		</div>
		<SearchBox bind:value={q} label="Search help" placeholder="Search help" width="300px" />
	</div>

	<section aria-labelledby="qs" class="stack" style="gap:14px">
		<div
			style="display:flex;justify-content:space-between;align-items:flex-end;gap:12px;flex-wrap:wrap"
		>
			<h2 id="qs" style="font-size:22px;line-height:28px">Quick start</h2>
			<a class="btn btn-pri" href="/machines/new"><Icon name="plus" />Create a machine</a>
		</div>
		<ol class="plain qs-grid">
			<li class="card stack qs-card reveal-rise" style="--i:0">
				<div aria-hidden="true" class="art" style="background:var(--muted)">
					<OsIcon kind="win" /><OsIcon kind="linux" /><OsIcon kind="mac" />
				</div>
				<div class="row" style="gap:10px">
					<span class="num-dot">1</span>
					<h3 style="font-size:18px">Create a machine</h3>
				</div>
				<p class="sm muted">
					On Machines, press New machine. Pick Windows 11, keep Medium, and press Create machine.
					Ready in about 8 minutes, including one restart. If no base image exists yet, an admin
					prepares one on Images.
				</p>
			</li>
			<li class="card stack qs-card reveal-rise" style="--i:1">
				<div
					aria-hidden="true"
					class="art"
					style="background:var(--console-background);border:1px solid var(--console-border);flex-direction:column;align-items:stretch;justify-content:flex-start;padding:0"
				>
					<div
						style="height:20px;background:var(--console-toolbar);display:flex;align-items:center;gap:6px;padding-left:8px"
					>
						<span
							style="width:6px;height:6px;border-radius:9999px;background:var(--console-status-running)"
						></span><span
							style="width:60px;height:5px;border-radius:2px;background:var(--console-foreground);opacity:0.6"
						></span>
					</div>
					<div
						style="flex:1;background:linear-gradient(160deg,var(--console-border),var(--console-surface) 60%,var(--console-background))"
					></div>
				</div>
				<div class="row" style="gap:10px">
					<span class="num-dot">2</span>
					<h3 style="font-size:18px">Open its desktop</h3>
				</div>
				<p class="sm muted">
					Press Open desktop to see its screen in the browser. Ctrl+Alt+Del and paste are in the
					toolbar.
				</p>
			</li>
			<li class="card stack qs-card reveal-rise" style="--i:2">
				<div aria-hidden="true" class="art" style="background:var(--muted);padding:0 18px;gap:0">
					<span class="tl-dot" style="background:var(--status-running);border:0"></span><span
						class="tl-line"
					></span><span class="tl-dot"></span><span class="tl-line"></span><span
						class="tl-dot"
						style="background:var(--primary);border:0;width:14px;height:14px"
					></span>
				</div>
				<div class="row" style="gap:10px">
					<span class="num-dot">3</span>
					<h3 style="font-size:18px">Snapshot, then break it</h3>
				</div>
				<p class="sm muted">
					Take a snapshot before a risky change. Go back to this restores the machine exactly as it
					was.
				</p>
			</li>
		</ol>
	</section>

	<div class="split">
		<section class="card grow clip-card reveal-rise" style="--i:3" aria-labelledby="btns">
			<div class="pad" style="padding-bottom:8px">
				<h2 id="btns" class="sec-title">What does this button do?</h2>
				<p class="sm muted" style="margin-top:2px">
					Machine actions and whether they can be undone. The square shows the button style:
					high-contrast = main action, grey = everyday, red = destructive.
					<LearnMore page="snapshots" about="snapshots and Reset to clean" />
				</p>
			</div>
			<dl style="margin:0">
				{#each buttons as b (b.label)}
					<div class="btn-row">
						<dt class="btn-label" style="justify-self:start;--lbl:{lbl[b.kind]}">{b.label}</dt>
						<dd class="stack" style="gap:4px;margin:0">
							<span class="sm">{b.what}</span>
							<span class="xs" style="color:{safeColor[b.s]};font-weight:500">{b.safe}</span>
						</dd>
					</div>
				{/each}
			</dl>
			{#if buttons.length === 0}<p
					class="sm muted"
					style="padding:14px 20px;border-top:1px solid var(--border)"
				>
					No buttons match “{q.trim()}”.
				</p>{/if}
		</section>

		<div class="side-col stack" style="gap:20px;flex-basis:360px">
			<section class="card pad stack reveal-rise" aria-labelledby="ask" style="gap:12px;--i:4">
				<h2 id="ask" class="sec-title">Ask an admin</h2>
				<p class="sm muted">
					Admins manage invites, quotas, compute nodes, images, and software packs.
				</p>
				<SettingText
					key="team_contact"
					fallback=""
					canEdit={session.isAdmin}
					label="Team contact"
					placeholder="Ask in **#testlab** on Slack, or email lab-admins@example.com."
				/>
				{#if users.isPending}
					<Skeleton h="30px" />
				{:else if admins.length}
					<ul class="plain stack" style="gap:10px">
						{#each admins as a (a.id)}
							<li style="display:flex;gap:10px;align-items:center">
								<span class="avatar" aria-hidden="true">{initials(a.display_name)}</span>
								<span class="stack min-0" style="line-height:1.35">
									<span class="wrap-any" style="font-weight:600;font-size:13.5px">
										{a.display_name}
									</span><span class="xs muted wrap-any">
										{a.login}
									</span>
								</span>
							</li>
						{/each}
					</ul>
				{:else}
					<p class="sm muted">Couldn’t load the admin list.</p>
				{/if}
			</section>
			<section class="card pad stack reveal-rise" aria-labelledby="faq" style="gap:6px;--i:5">
				<h2 id="faq" class="sec-title" style="margin-bottom:6px">FAQ</h2>
				{#each faq as f (f.q)}
					<details class="faq">
						<summary>
							<span>{f.q}</span>
							<span class="faq-chev" aria-hidden="true">
								<Icon name="chevronDown" size={14} />
							</span>
						</summary>
						<p class="sm muted">{f.a} <LearnMore page={f.doc} about={f.about} /></p>
					</details>
				{/each}
				{#if faq.length === 0}
					<div class="row">
						<span class="sm muted">No questions match “{q.trim()}”.</span><button
							type="button"
							class="btn btn-gh btn-sm"
							onclick={() => (q = '')}
						>
							Clear search
						</button>
					</div>
				{/if}
			</section>
		</div>
	</div>
</div>

<style>
	.qs-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(260px, 100%), 1fr));
		gap: 16px;
	}
	.qs-card {
		padding: 18px;
		gap: 12px;
		transition:
			border-color var(--duration-fast) var(--ease-snappy),
			box-shadow var(--duration-fast) var(--ease-snappy),
			transform var(--duration-fast) var(--ease-spring);
	}
	.qs-card:hover {
		border-color: var(--input);
		box-shadow: var(--shadow-sm);
		transform: translateY(-1px);
	}
	.art {
		height: 96px;
		border-radius: 8px;
		display: flex;
		gap: 8px;
		align-items: center;
		justify-content: center;
		padding: 12px;
		overflow: hidden;
	}
	.num-dot {
		width: 28px;
		height: 28px;
		border-radius: 9999px;
		background: var(--primary);
		color: var(--primary-foreground);
		display: grid;
		place-items: center;
		font-weight: 700;
		font-size: 13px;
		flex: none;
	}
	.tl-dot {
		width: 12px;
		height: 12px;
		border-radius: 9999px;
		border: 2px solid var(--input);
		background: var(--card);
		flex: none;
	}
	.tl-line {
		flex: 1;
		height: 2px;
		background: var(--border);
	}
	.faq {
		border-top: 1px solid var(--border);
		padding: 10px 0;
	}
	.faq summary {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 10px;
		list-style: none;
		cursor: pointer;
		font-weight: 600;
		font-size: 14px;
		padding: 4px 6px;
		margin: -4px -6px;
		border-radius: 6px;
		transition:
			background var(--duration-fast) var(--ease-snappy),
			color var(--duration-fast) var(--ease-snappy);
	}
	.faq summary::-webkit-details-marker {
		display: none;
	}
	.faq summary:hover {
		background: var(--hover);
	}
	.faq summary:focus-visible {
		outline: none;
		box-shadow:
			0 0 0 2px var(--card),
			0 0 0 4px var(--ring);
	}
	.faq-chev {
		display: inline-flex;
		align-items: center;
		justify-content: center;
		flex: none;
		color: var(--muted-foreground);
		transition:
			transform var(--t-mid) var(--ease-spring),
			color var(--duration-fast) var(--ease-snappy);
	}
	.faq summary:hover .faq-chev {
		color: var(--foreground);
	}
	.faq[open] .faq-chev {
		transform: rotate(180deg);
		color: var(--foreground);
	}
	.faq p {
		margin-top: 8px;
	}
	.faq[open] p {
		animation: tl-rise-in var(--duration-fast) var(--ease-spring) both;
	}
	.btn-row {
		display: grid;
		grid-template-columns: 170px minmax(0, 1fr);
		gap: 16px;
		align-items: start;
		padding: 14px 20px;
		border-top: 1px solid var(--border);
		transition: background var(--duration-fast) var(--ease-snappy);
	}
	.btn-row:hover {
		background: var(--hover);
	}
	@media (prefers-reduced-motion: reduce) {
		.qs-card,
		.faq-chev,
		.faq[open] p {
			animation: none;
			transition: none;
		}
		.qs-card:hover {
			transform: none;
		}
	}
	@media (max-width: 560px) {
		.btn-row {
			grid-template-columns: minmax(0, 1fr);
			gap: 8px;
		}
	}
</style>
