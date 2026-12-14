<script lang="ts">
	// Live multi-node fleet topology diagram (`/admin/nodes`):
	// Monochrome architectural blueprint canvas linking the Controller hub to every worker node.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
	import { isNodeUpdating } from '#lib/domain/nodes.js';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	let { nodes, machines }: { nodes: NodeInfo[]; machines: Machine[] } = $props();

	type NodeVisualState = 'online' | 'draining' | 'updating' | 'offline';
	interface TopologyNode {
		node: NodeInfo;
		state: NodeVisualState;
		providerLabel: string;
		vmLabel: string;
		ramPct: number;
	}

	const DESKTOP_W = 880;
	const DESKTOP_CARD_W = 248;
	const DESKTOP_CARD_H = 68;
	const DESKTOP_GAP = 16;
	const DESKTOP_HUB_W = 168;
	const DESKTOP_HUB_H = 78;

	const MOBILE_W = 340;
	const MOBILE_HUB_X = 14;
	const MOBILE_HUB_Y = 14;
	const MOBILE_HUB_W = 312;
	const MOBILE_HUB_H = 50;
	const MOBILE_RAIL_X = 30;
	const MOBILE_CARD_X = 56;
	const MOBILE_CARD_W = 270;
	const MOBILE_CARD_H = 64;
	const MOBILE_GAP = 12;
	const MOBILE_START_Y = 82;

	const STATE_LABELS: Record<NodeVisualState, string> = {
		online: 'Online',
		draining: 'Draining',
		updating: 'Updating',
		offline: 'Offline'
	};
	const PROVIDER_LABELS: Record<ProviderKind, string> = {
		libvirt: 'KVM',
		tart: 'Tart',
		container: 'Container'
	};

	const visualState = (n: NodeInfo): NodeVisualState =>
		isNodeUpdating(n.update_state)
			? 'updating'
			: n.status === 'offline'
				? 'offline'
				: n.draining
					? 'draining'
					: 'online';

	const clipLabel = (text: string, maxChars: number) =>
		text.length > maxChars ? `${text.slice(0, maxChars - 1)}…` : text;

	function nodeRamPct(node: NodeInfo): number {
		const cap = node.capacity;
		if (node.status !== 'online' || !cap || cap.memory_total_mib <= 0) return 0;
		const pool = Math.max(1, cap.memory_total_mib - cap.memory_reserved_mib);
		return Math.min(
			100,
			Math.round((Math.max(0, cap.memory_total_mib - cap.memory_available_mib) / pool) * 100)
		);
	}

	const topoNodes = $derived<TopologyNode[]>(
		nodes.map((node) => {
			const assigned = machines.filter(
				(m) => m.node_id === node.id && m.state !== 'archived'
			).length;
			const running =
				node.status === 'online' && node.capacity
					? node.capacity.running_vms
					: machines.filter(
							(m) =>
								m.node_id === node.id &&
								(m.state === 'running' || m.state === 'starting' || m.state === 'creating')
						).length;
			const vmLabel =
				node.status === 'online' && node.capacity && node.capacity.max_vms > 0
					? `${running}/${node.capacity.max_vms} VMs`
					: `${assigned} ${assigned === 1 ? 'VM' : 'VMs'}`;
			return {
				node,
				state: visualState(node),
				providerLabel: PROVIDER_LABELS[node.provider],
				vmLabel,
				ramPct: nodeRamPct(node)
			};
		})
	);

	const summary = $derived.by(() => {
		let draining = 0;
		let updating = 0;
		let offline = 0;
		let connected = 0;
		let activeVms = 0;
		for (const item of topoNodes) {
			if (item.node.status === 'online') {
				connected += 1;
				activeVms += item.node.capacity?.running_vms ?? 0;
			}
			if (item.state === 'updating') updating += 1;
			else if (item.state === 'offline') offline += 1;
			else if (item.state === 'draining') draining += 1;
		}
		const parts = [
			`${connected} of ${nodes.length} ${nodes.length === 1 ? 'node' : 'nodes'} connected`,
			updating > 0 ? `${updating} updating` : '',
			draining > 0 ? `${draining} draining` : '',
			offline > 0 ? `${offline} offline` : '',
			`${activeVms} running`
		].filter(Boolean);
		return { updating, connected, activeVms, summaryText: parts.join(' · ') };
	});

	const desktop = $derived.by(() => {
		const count = topoNodes.length;
		if (count === 1 && topoNodes[0]) {
			const height = 144;
			const cy = height / 2;
			const hubX = 124;
			const hubPortX = hubX + DESKTOP_HUB_W;
			const cardX = 508;
			const span = (cardX - hubPortX) / 2;
			return {
				height,
				hubX,
				hubY: cy - DESKTOP_HUB_H / 2,
				placements: [
					{
						item: topoNodes[0],
						cardX,
						cardY: cy - DESKTOP_CARD_H / 2,
						portX: cardX,
						portY: cy,
						hubPortX,
						hubPortY: cy,
						path: `M ${hubPortX} ${cy} C ${hubPortX + span} ${cy}, ${cardX - span} ${cy}, ${cardX} ${cy}`
					}
				]
			};
		}

		const leftCount = Math.ceil(count / 2);
		const sides = [
			{ items: topoNodes.slice(0, leftCount), left: true },
			{ items: topoNodes.slice(leftCount), left: false }
		];
		const maxRows = Math.max(sides[0]!.items.length, sides[1]!.items.length);
		const pitch = DESKTOP_CARD_H + DESKTOP_GAP;
		const height = Math.max(176, 48 + maxRows * DESKTOP_CARD_H + (maxRows - 1) * DESKTOP_GAP);
		const cy = height / 2;
		const hubX = (DESKTOP_W - DESKTOP_HUB_W) / 2;
		const placements = [];

		for (const { items, left } of sides) {
			const totalH = items.length * DESKTOP_CARD_H + Math.max(0, items.length - 1) * DESKTOP_GAP;
			const startY = (height - totalH) / 2;
			for (const [i, item] of items.entries()) {
				const cardX = left ? 24 : DESKTOP_W - 24 - DESKTOP_CARD_W;
				const cardY = startY + i * pitch;
				const portX = left ? cardX + DESKTOP_CARD_W : cardX;
				const portY = cardY + DESKTOP_CARD_H / 2;
				const hubPortX = left ? hubX : hubX + DESKTOP_HUB_W;
				const hubPortY = cy + (items.length > 1 ? (i - (items.length - 1) / 2) * 10 : 0);
				const ctrl = Math.abs(portX - hubPortX) * 0.52 * (left ? -1 : 1);
				placements.push({
					item,
					cardX,
					cardY,
					portX,
					portY,
					hubPortX,
					hubPortY,
					path: `M ${hubPortX} ${hubPortY} C ${hubPortX + ctrl} ${hubPortY}, ${portX - ctrl} ${portY}, ${portX} ${portY}`
				});
			}
		}
		return { height, hubX, hubY: cy - DESKTOP_HUB_H / 2, placements };
	});

	const mobile = $derived.by(() => {
		const pitch = MOBILE_CARD_H + MOBILE_GAP;
		const placements = topoNodes.map((item, i) => {
			const cardY = MOBILE_START_Y + i * pitch;
			const portY = cardY + MOBILE_CARD_H / 2;
			return {
				item,
				cardY,
				portY,
				path: `M ${MOBILE_RAIL_X} ${MOBILE_HUB_Y + MOBILE_HUB_H} L ${MOBILE_RAIL_X} ${portY - 16} C ${MOBILE_RAIL_X} ${portY - 2}, ${MOBILE_RAIL_X + 8} ${portY}, ${MOBILE_CARD_X} ${portY}`
			};
		});
		return {
			height:
				MOBILE_START_Y +
				topoNodes.length * MOBILE_CARD_H +
				Math.max(0, topoNodes.length - 1) * MOBILE_GAP +
				16,
			placements
		};
	});
</script>

{#snippet hubMark(x: number, y: number)}
	<g transform="translate({x}, {y}) scale(0.5)">
		<rect
			x="3"
			y="3.5"
			width="26"
			height="22"
			rx="6"
			fill="none"
			stroke="var(--foreground)"
			stroke-width="2.6"
		/>
		<path
			d="M4.25 16.6C8.1 14.6 12 14.6 16 16.6S23.9 18.6 27.75 16.6V19.5A4.75 4.75 0 0 1 23 24.25H9A4.75 4.75 0 0 1 4.25 19.5Z"
			fill="var(--primary)"
		/>
		<path
			d="M11.5 29.25H20.5"
			stroke="var(--foreground)"
			stroke-width="2.6"
			stroke-linecap="round"
		/>
	</g>
{/snippet}

{#snippet workerCard(item: TopologyNode, x: number, y: number, w: number, h: number)}
	{@const n = item.node}
	{@const st = item.state}
	{@const metaText = `${item.providerLabel} · ${n.arch}`}
	{@const pillW = Math.min(138, Math.max(54, metaText.length * 6 + 14))}
	<g class="node-group state-{st}" transform="translate({x}, {y})">
		<rect class="node-card" x="0" y="0" width={w} height={h} rx="10" />
		<g transform="translate(18, 22)">
			{#if st === 'online'}
				<circle class="st-ok" cx="0" cy="0" r="3.8" />
			{:else if st === 'updating'}
				<circle class="st-ring" cx="0" cy="0" r="3.6" />
			{:else if st === 'draining'}
				<rect class="st-warn" x="-3.4" y="-3.4" width="2.4" height="6.8" rx="0.8" />
				<rect class="st-warn" x="1" y="-3.4" width="2.4" height="6.8" rx="0.8" />
			{:else}
				<rect class="st-err" x="-3.3" y="-3.3" width="6.6" height="6.6" rx="1.2" />
			{/if}
		</g>
		<text class="node-name" x="30" y="25">{clipLabel(n.name, 20)}</text>
		<text class="node-state-lbl state-lbl-{st}" x={w - 12} y="25" text-anchor="end">
			{STATE_LABELS[st]}
		</text>
		<rect class="meta-pill" x="12" y={h - 30} width={pillW} height="18" rx="4.5" />
		<text class="meta-text" x="19" y={h - 17.5}>{clipLabel(metaText, 19)}</text>
		<text class="vm-count" x={w - 12} y={h - 17.5} text-anchor="end">{item.vmLabel}</text>
		{#if st !== 'offline' && item.ramPct > 0}
			<rect class="cap-track" x="12" y={h - 6} width={w - 24} height="2" rx="1" />
			<rect
				class="cap-fill {item.ramPct >= 85 || st === 'draining' ? 'warn' : ''}"
				x="12"
				y={h - 6}
				width={Math.max(4, ((w - 24) * item.ramPct) / 100)}
				height="2"
				rx="1"
			/>
		{/if}
	</g>
{/snippet}

<section class="card clip-card topo-card" aria-labelledby="fleet-topo-title">
	<div class="topo-head between">
		<div class="stack g-2 min-0">
			<h2 id="fleet-topo-title" class="sec-title">Fleet topology</h2>
			<p class="xs muted num">{summary.summaryText}</p>
		</div>
		<div class="topo-legend row g-12 xs muted" aria-hidden="true">
			<span class="topo-key ok"><StatusShape shape="circle" size={8} />Online</span>
			{#if summary.updating > 0}
				<span class="topo-key warn"><StatusShape shape="ring" size={8} />Updating</span>
			{/if}
			<span class="topo-key warn"><StatusShape shape="bars" size={8} />Draining</span>
			<span class="topo-key err"><StatusShape shape="square" size={8} />Offline</span>
		</div>
	</div>

	<div class="topo-canvas" aria-hidden="true">
		<svg class="topo-svg topo-desktop" viewBox="0 0 {DESKTOP_W} {desktop.height}" width="100%">
			{#each desktop.placements as p (p.item.node.id)}
				<g class="link-group state-{p.item.state}">
					<path class="link-track" d={p.path} />
					<circle class="port-dot" cx={p.hubPortX} cy={p.hubPortY} r="3" />
					<circle class="port-dot" cx={p.portX} cy={p.portY} r="3.2" />
				</g>
			{/each}
			<g transform="translate({desktop.hubX}, {desktop.hubY})">
				<rect class="hub-card" x="0" y="0" width={DESKTOP_HUB_W} height={DESKTOP_HUB_H} rx="12" />
				<rect class="hub-badge" x="14" y="16" width="28" height="28" rx="7" />
				{@render hubMark(20, 22)}
				<text class="hub-title" x="50" y="29">Controller</text>
				<text class="hub-sub" x="50" y="44">WSS hub</text>
				<line class="hub-rule" x1="14" y1="54" x2={DESKTOP_HUB_W - 14} y2="54" />
				<circle class={summary.connected > 0 ? 'st-ok' : 'st-off'} cx="20" cy="66" r="3.2" />
				<text class="hub-meta" x="30" y="69">
					{summary.connected}/{nodes.length} online · {summary.activeVms} active
				</text>
			</g>
			{#each desktop.placements as p (p.item.node.id)}
				{@render workerCard(p.item, p.cardX, p.cardY, DESKTOP_CARD_W, DESKTOP_CARD_H)}
			{/each}
		</svg>

		<svg class="topo-svg topo-mobile" viewBox="0 0 {MOBILE_W} {mobile.height}" width="100%">
			{#each mobile.placements as p (p.item.node.id)}
				<g class="link-group state-{p.item.state}">
					<path class="link-track" d={p.path} />
					<circle class="port-dot" cx={MOBILE_CARD_X} cy={p.portY} r="3" />
				</g>
			{/each}
			<g transform="translate({MOBILE_HUB_X}, {MOBILE_HUB_Y})">
				<rect class="hub-card" x="0" y="0" width={MOBILE_HUB_W} height={MOBILE_HUB_H} rx="10" />
				<rect class="hub-badge" x="12" y="11" width="28" height="28" rx="7" />
				{@render hubMark(18, 17)}
				<text class="hub-title" x="48" y="24">Controller</text>
				<text class="hub-sub" x="48" y="38">
					{summary.connected}/{nodes.length} online · {summary.activeVms} active
				</text>
				<circle
					class="port-dot {summary.connected > 0 ? 'hub-port-ok' : ''}"
					cx={MOBILE_RAIL_X - MOBILE_HUB_X}
					cy={MOBILE_HUB_H}
					r="3.2"
				/>
			</g>
			{#each mobile.placements as p (p.item.node.id)}
				{@render workerCard(p.item, MOBILE_CARD_X, p.cardY, MOBILE_CARD_W, MOBILE_CARD_H)}
			{/each}
		</svg>
	</div>
</section>

<style>
	.topo-head {
		padding: 16px 20px;
		border-bottom: 1px solid var(--border);
	}
	.topo-legend {
		flex: none;
		flex-wrap: wrap;
	}
	.topo-key {
		display: inline-flex;
		align-items: center;
		gap: 5px;
	}
	.topo-key.ok {
		color: var(--status-running-text);
	}
	.topo-key.warn {
		color: var(--status-busy-text);
	}
	.topo-key.err {
		color: var(--status-error-text);
	}
	.topo-canvas {
		background:
			radial-gradient(color-mix(in srgb, var(--foreground) 9%, transparent) 1px, transparent 1px) 0
				0 / 20px 20px,
			var(--muted);
		overflow: hidden;
	}
	.topo-svg {
		display: block;
		height: auto;
	}
	.topo-mobile {
		display: none;
	}
	@media (max-width: 640px) {
		.topo-desktop {
			display: none;
		}
		.topo-mobile {
			display: block;
		}
	}
	.hub-card,
	.node-card {
		fill: var(--card);
		stroke: var(--border);
		stroke-width: 1.25;
	}
	.hub-badge,
	.meta-pill {
		fill: var(--muted);
		stroke: var(--border);
		stroke-width: 1;
	}
	.hub-rule {
		stroke: var(--border);
		stroke-width: 1;
	}
	.hub-title,
	.node-name {
		fill: var(--foreground);
		font-family: var(--font-sans);
		font-size: 13px;
		font-weight: 600;
	}
	.hub-sub,
	.meta-text,
	.vm-count {
		fill: var(--muted-foreground);
		font-family: var(--font-mono);
		font-size: 10.5px;
	}
	.hub-meta {
		fill: var(--muted-foreground);
		font-family: var(--font-mono);
		font-size: 9.5px;
	}
	.node-state-lbl {
		font-family: var(--font-sans);
		font-size: 10.5px;
		font-weight: 600;
	}
	.state-lbl-online {
		fill: var(--status-running-text);
	}
	.state-lbl-draining,
	.state-lbl-updating {
		fill: var(--status-busy-text);
	}
	.state-lbl-offline {
		fill: var(--status-error-text);
	}
	.st-ok {
		fill: var(--status-running);
	}
	.st-warn {
		fill: var(--status-busy);
	}
	.st-err {
		fill: var(--status-error);
	}
	.st-off {
		fill: var(--muted-foreground);
	}
	.st-ring {
		fill: none;
		stroke: var(--status-busy);
		stroke-width: 2;
	}
	.link-track {
		fill: none;
		stroke: var(--border);
		stroke-width: 1.6;
	}
	.link-group.state-online .link-track {
		stroke: color-mix(in srgb, var(--status-running) 55%, var(--border));
	}
	.link-group.state-draining .link-track,
	.link-group.state-updating .link-track {
		stroke: color-mix(in srgb, var(--status-busy) 55%, var(--border));
		stroke-dasharray: 5 4;
	}
	.link-group.state-offline .link-track {
		stroke: color-mix(in srgb, var(--status-error) 45%, var(--border));
		stroke-dasharray: 3 4;
	}
	.port-dot {
		fill: var(--card);
		stroke: var(--border);
		stroke-width: 1.5;
	}
	.link-group.state-online .port-dot,
	.hub-port-ok {
		stroke: var(--status-running);
	}
	.link-group.state-draining .port-dot,
	.link-group.state-updating .port-dot {
		stroke: var(--status-busy);
	}
	.link-group.state-offline .port-dot {
		stroke: var(--status-error);
	}
	.node-group.state-offline {
		opacity: 0.72;
	}
	.cap-track {
		fill: var(--muted);
	}
	.cap-fill {
		fill: var(--foreground);
		opacity: 0.55;
	}
	.cap-fill.warn {
		fill: var(--status-busy);
		opacity: 0.85;
	}
</style>
