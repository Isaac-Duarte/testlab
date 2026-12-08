<script lang="ts">
	// Help: quick start, every machine button in plain words, who the admins are (plus the
	// admin-written team contact, ADR-0002 #11), and a FAQ. Everything else is static.
	// (In-app help lives at /help; the Starlight docs will live at /docs, WP-16.)
	import { capacityQuery, getSession, usersQuery } from '#lib/data/queries.svelte.js';
	import { SHARE_HELP } from '#lib/domain/sharing.js';
	import SettingText from '#lib/ui/SettingText.svelte';
	import { gb, initials } from '#lib/domain/format.js';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const users = usersQuery();
	const cap = capacityQuery();
	let q = $state('');

	type Safety = 'ok' | 'mid' | 'care';
	const BUTTONS: { label: string; kind: 'pri' | 'sec' | 'red'; what: string; safe: string; s: Safety }[] = [
		{ label: 'Open desktop', kind: 'pri', what: 'Shows the machine’s screen in this browser tab. Close the tab and the machine keeps running.', safe: 'Always safe', s: 'ok' },
		{ label: 'Open terminal', kind: 'pri', what: 'For machines without a desktop, like Ubuntu Server. A command line in the browser.', safe: 'Always safe', s: 'ok' },
		{ label: 'Start', kind: 'pri', what: 'Turns a stopped machine on. It takes RAM from the host again, so it may say there isn’t room.', safe: 'Safe', s: 'ok' },
		{ label: 'Stop', kind: 'sec', what: 'Shuts the machine down like a normal shutdown. It keeps its disk and snapshots and uses no RAM while stopped.', safe: 'Safe. Start it again any time.', s: 'ok' },
		{ label: 'Force stop', kind: 'sec', what: 'Pulls the plug. Only for when Stop hangs; unsaved work inside the machine is lost.', safe: 'Use with care', s: 'mid' },
		{ label: 'Take snapshot', kind: 'sec', what: 'Saves the whole machine as it is right now, disk and memory, so you can come back to this moment.', safe: 'Always safe', s: 'ok' },
		{ label: 'Go back to this', kind: 'sec', what: 'Returns the machine to a snapshot. Anything after it is lost, but we offer to snapshot the current state first.', safe: 'Undo by snapshotting first', s: 'mid' },
		{ label: 'Reset to clean', kind: 'sec', what: 'Goes back to clean: the machine right after Testlab set it up, before the agent and your changes. The agent goes too. Your other snapshots stay.', safe: 'Undo by snapshotting first', s: 'mid' },
		{ label: 'Share with team', kind: 'sec', what: `${SHARE_HELP} Only you and admins can delete it, go back to a snapshot or stop sharing.`, safe: 'Turn it off any time', s: 'ok' },
		{ label: 'Delete machine', kind: 'red', what: 'Removes the machine, its disk and all its snapshots for good. You type its name to confirm.', safe: 'Can’t be undone', s: 'care' }
	];

	const FAQ = $derived.by(() => {
		const c = cap.data;
		const ramAnswer = c
			? `The host has ${gb(c.memory_total_mib)}. ${gb(c.memory_reserved_mib)} is held back for other services on it, so ${gb(c.memory_total_mib - c.memory_reserved_mib)} is for machines. The bar on Machines shows how much of that is in use.`
			: 'Some of the host’s RAM is held back for other services; the rest is for machines. The bar on Machines shows how much of it is in use.';
		return [
			{ q: 'Why can’t I start my machine?', a: 'Usually because the host is short of RAM or you’ve reached your RAM quota. The message says which, with the numbers. Your quota counts running machines only, so stopping one you aren’t using frees room. Or pick a smaller size, or ask an admin for more.' },
			{ q: 'How much RAM is there?', a: ramAnswer },
			{ q: 'Who can see and use my machines?', a: 'Everyone on the team can see every machine and what happened on it. Only you and admins can open, start or stop yours, unless you share it with the team: then every teammate can open and use it too. Deleting it, going back to a snapshot and sharing stay with you and admins. A shared machine still counts against your quota.' },
			{ q: 'Snapshot or reset to clean?', a: 'A snapshot is a moment you chose to save. Clean = the machine right after Testlab set it up, before the agent and your changes. Reset to clean goes back to that one.' },
			{ q: 'Does every machine need the ControlUp agent?', a: 'No. Pick an agent profile when you create a machine, or later on its Agent tab. Windows installs automatically (after a before-agent snapshot); other systems follow steps an admin writes, until their installers arrive.' },
			{ q: 'What happens when a machine deletes itself?', a: 'Nothing deletes itself: machines stay until you delete them. Automatic deletion is coming; when it does, Testlab reminds you the day before, then stops the machine and keeps it 7 days so you can restore it, then deletes it with its snapshots.' },
			{ q: 'Why can’t I open a machine’s screen?', a: 'It has to be running. If it says it can’t show the machine in the browser yet, its display type isn’t supported; ask an admin to switch it.' }
		];
	});

	const needle = $derived(q.trim().toLowerCase());
	const buttons = $derived(BUTTONS.filter((b) => !needle || `${b.label} ${b.what}`.toLowerCase().includes(needle)));
	const faq = $derived(FAQ.filter((f) => !needle || `${f.q} ${f.a}`.toLowerCase().includes(needle)));
	const admins = $derived((users.data ?? []).filter((u) => u.role === 'admin'));
	const lbl = { pri: 'var(--primary)', sec: 'var(--muted-foreground)', red: 'var(--status-error)' };
	const safeColor = { ok: 'var(--status-running-text)', mid: 'var(--status-busy-text)', care: 'var(--status-error-text)' };
</script>

<svelte:head><title>Help · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Help</h1>
			<p class="lead">Testlab in five minutes. Still stuck? Ask an admin; their names are below.</p>
		</div>
		<SearchBox bind:value={q} label="Search help" placeholder="Search help, e.g. snapshot" width="300px" />
	</div>

	<section aria-labelledby="qs" class="stack" style="gap:14px">
		<div style="display:flex;justify-content:space-between;align-items:flex-end;gap:12px;flex-wrap:wrap">
			<h2 id="qs" style="font-size:22px;line-height:28px">Quick start: your first machine in 3 steps</h2>
			<a class="btn btn-pri" href="/machines/new"><Icon name="plus" />Create a machine</a>
		</div>
		<ol class="plain" style="display:grid;grid-template-columns:repeat(auto-fit,minmax(260px,1fr));gap:16px">
			<li class="card stack" style="padding:18px;gap:12px">
				<div aria-hidden="true" class="art" style="background:var(--muted)"><OsIcon kind="win" /><OsIcon kind="linux" /><OsIcon kind="cros" /></div>
				<div class="row" style="gap:10px"><span class="num-dot">1</span><h3 style="font-size:18px">Create a machine</h3></div>
				<p class="sm muted">Press New machine on the Machines page. Pick Windows 11, keep the Medium size, and press Create machine. It’s ready in about 8 minutes, including one automatic restart. (If it says a base image is missing, an admin prepares it once on Images.)</p>
			</li>
			<li class="card stack" style="padding:18px;gap:12px">
				<div aria-hidden="true" class="art" style="background:var(--console-background);border:1px solid var(--console-border);flex-direction:column;align-items:stretch;justify-content:flex-start;padding:0">
					<div style="height:20px;background:var(--console-toolbar);display:flex;align-items:center;gap:6px;padding-left:8px"><span style="width:6px;height:6px;border-radius:9999px;background:#3CCB7F"></span><span style="width:60px;height:5px;border-radius:2px;background:#C9D1E4;opacity:0.6"></span></div>
					<div style="flex:1;background:linear-gradient(160deg,#123a6b,#0a1c38 60%,#081428)"></div>
				</div>
				<div class="row" style="gap:10px"><span class="num-dot">2</span><h3 style="font-size:18px">Open its desktop</h3></div>
				<p class="sm muted">Press Open desktop. The machine’s screen appears right here in the browser. Ctrl+Alt+Del and pasting text are in the dark bar on top.</p>
			</li>
			<li class="card stack" style="padding:18px;gap:12px">
				<div aria-hidden="true" class="art" style="background:var(--muted);padding:0 18px;gap:0">
					<span class="tl-dot" style="background:var(--status-running);border:0"></span><span class="tl-line"></span><span class="tl-dot"></span><span class="tl-line"></span><span class="tl-dot" style="background:var(--primary);border:0;width:14px;height:14px"></span>
				</div>
				<div class="row" style="gap:10px"><span class="num-dot">3</span><h3 style="font-size:18px">Snapshot, then break it</h3></div>
				<p class="sm muted">Before a risky change, press Take snapshot. When the test is done, Go back to this puts the machine back exactly as it was. Nothing is lost by trying.</p>
			</li>
		</ol>
	</section>

	<div class="split">
		<section class="card grow" aria-labelledby="btns" style="overflow:hidden">
			<div class="pad" style="padding-bottom:8px">
				<h2 id="btns" class="sec-title">What does this button do?</h2>
				<p class="sm muted" style="margin-top:2px">
					Every button on a machine, what it does, and whether you can undo it. These are names, not buttons: the square shows the colour it has in Testlab (blue = main action, grey = everyday, red = removes something).
				</p>
			</div>
			<dl style="margin:0">
				{#each buttons as b (b.label)}
					<div style="display:grid;grid-template-columns:170px minmax(0,1fr);gap:16px;align-items:start;padding:14px 20px;border-top:1px solid var(--border)">
						<dt class="btn-label" style="justify-self:start;--lbl:{lbl[b.kind]}">{b.label}</dt>
						<dd class="stack" style="gap:4px;margin:0">
							<span class="sm">{b.what}</span>
							<span class="xs" style="color:{safeColor[b.s]};font-weight:500">{b.safe}</span>
						</dd>
					</div>
				{/each}
			</dl>
			{#if buttons.length === 0}<p class="sm muted" style="padding:14px 20px;border-top:1px solid var(--border)">No buttons match “{q.trim()}”.</p>{/if}
		</section>

		<div class="side-col stack" style="gap:20px;flex-basis:360px">
			<section class="card pad stack" aria-labelledby="ask" style="gap:12px">
				<h2 id="ask" class="sec-title">Ask an admin</h2>
				<p class="sm muted">Admins can change quotas, add images and agent profiles, and look after the host. This list updates itself from Team.</p>
				<SettingText
					key="team_contact"
					fallback=""
					canEdit={session.isAdmin}
					label="Team contact"
					placeholder="e.g. Ask in **#testlab** on Slack, or email lab-admins@example.com."
				/>
				{#if users.isPending}
					<Skeleton h="30px" />
				{:else if admins.length}
					<ul class="plain stack" style="gap:10px">
						{#each admins as a (a.id)}
							<li style="display:flex;gap:10px;align-items:center">
								<span class="avatar" aria-hidden="true">{initials(a.display_name)}</span>
								<span class="stack" style="line-height:1.35"><span style="font-weight:600;font-size:13.5px">{a.display_name}</span><span class="xs muted">{a.login}</span></span>
							</li>
						{/each}
					</ul>
				{:else}
					<p class="sm muted">Couldn’t load the admin list. Whoever set up Testlab for your team is an admin.</p>
				{/if}
			</section>
			<section class="card pad stack" aria-labelledby="faq" style="gap:6px">
				<h2 id="faq" class="sec-title" style="margin-bottom:6px">Questions people ask</h2>
				{#each faq as f (f.q)}
					<details class="faq">
						<summary>{f.q}</summary>
						<p class="sm muted">{f.a}</p>
					</details>
				{/each}
				{#if faq.length === 0}
					<div class="row"><span class="sm muted">No questions match “{q.trim()}”.</span><button type="button" class="btn btn-gh btn-sm" onclick={() => (q = '')}>Clear the search</button></div>
				{/if}
			</section>
		</div>
	</div>
</div>

<style>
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
		cursor: pointer;
		font-weight: 600;
		font-size: 14px;
		border-radius: 6px;
	}
	.faq summary:focus-visible {
		outline: none;
		box-shadow: 0 0 0 2px var(--card), 0 0 0 4px var(--ring);
	}
	.faq p {
		margin-top: 8px;
	}
</style>
