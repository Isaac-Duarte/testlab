<script lang="ts">
	// Live multi-node fleet topology diagram (`/admin/nodes`):
	// Pure monochrome architectural blueprint dot-grid canvas showing the central Controller hub
	// linked via curved SVG cubic bezier paths to every enrolled KVM and Tart worker node.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
	import { isNodeUpdating } from '#lib/domain/nodes.js';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	let {
		nodes,
		machines
	}: {
		nodes: NodeInfo[];
		machines: Machine[];
	} = $props();

	type NodeVisualState = 'online' | 'draining' | 'updating' | 'offline';

	interface TopologyNode {
		node: NodeInfo;
		state: NodeVisualState;
		providerLabel: string;
		vmLabel: string;
		ramPct: number;
		delaySec: number;
	}

	interface DesktopPlacement {
		item: TopologyNode;
		side: 'left' | 'right';
		cardX: number;
		cardY: number;
		portX: number;
		portY: number;
		hubPortX: number;
		hubPortY: number;
		path: string;
	}

	interface MobilePlacement {
		item: TopologyNode;
		cardY: number;
		portY: number;
		path: string;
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

	function visualState(node: NodeInfo): NodeVisualState {
		if (isNodeUpdating(node.update_state)) return 'updating';
		if (node.status === 'offline') return 'offline';
		if (node.draining) return 'draining';
		return 'online';
	}

	function stateLabel(st: NodeVisualState): string {
		switch (st) {
			case 'online':
				return 'Online';
			case 'draining':
				return 'Draining';
			case 'updating':
				return 'Updating';
			case 'offline':
				return 'Offline';
		}
	}

	function providerLabel(provider: ProviderKind): string {
		switch (provider) {
			case 'libvirt':
				return 'KVM';
			case 'tart':
				return 'Tart';
			case 'container':
				return 'Container';
		}
	}

	function clipLabel(text: string, maxChars: number): string {
		return text.length > maxChars ? `${text.slice(0, maxChars - 1)}…` : text;
	}

	function nodeRamPct(node: NodeInfo): number {
		const cap = node.capacity;
		if (node.status !== 'online' || !cap || cap.memory_total_mib <= 0) return 0;
		const pool = Math.max(1, cap.memory_total_mib - cap.memory_reserved_mib);
		const used = Math.max(0, cap.memory_total_mib - cap.memory_available_mib);
		return Math.min(100, Math.round((used / pool) * 100));
	}

	const topoNodes = $derived<TopologyNode[]>(
		nodes.map((node, index) => {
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
				providerLabel: providerLabel(node.provider),
				vmLabel,
				ramPct: nodeRamPct(node),
				delaySec: Number(((index * 0.55) % 2.2).toFixed(2))
			};
		})
	);

	const summary = $derived.by(() => {
		let online = 0;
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
			if (item.state === 'updating') {
				updating += 1;
			} else if (item.state === 'offline') {
				offline += 1;
			} else if (item.state === 'draining') {
				draining += 1;
			} else {
				online += 1;
			}
		}
		const parts = [
			`${connected} of ${nodes.length} ${nodes.length === 1 ? 'node' : 'nodes'} connected`
		];
		if (updating > 0) parts.push(`${updating} updating`);
		if (draining > 0) parts.push(`${draining} draining`);
		if (offline > 0) parts.push(`${offline} offline`);
		parts.push(`${activeVms} running`);

		return {
			online,
			draining,
			updating,
			offline,
			connected,
			activeVms,
			summaryText: parts.join(' · ')
		};
	});

	const desktop = $derived.by(() => {
		const count = topoNodes.length;
		const single = topoNodes[0];
		if (count === 1 && single) {
			const height = 144;
			const cy = height / 2;
			const hubX = 124;
			const hubY = cy - DESKTOP_HUB_H / 2;
			const hubPortX = hubX + DESKTOP_HUB_W;
			const cardX = 508;
			const cardY = cy - DESKTOP_CARD_H / 2;
			const portX = cardX;
			const span = (portX - hubPortX) / 2;
			const path = `M ${hubPortX} ${cy} C ${hubPortX + span} ${cy}, ${portX - span} ${cy}, ${portX} ${cy}`;
			const placements: DesktopPlacement[] = [
				{
					item: single,
					side: 'right',
					cardX,
					cardY,
					portX,
					portY: cy,
					hubPortX,
					hubPortY: cy,
					path
				}
			];
			return { height, hubX, hubY, placements };
		}

		const leftCount = Math.ceil(count / 2);
		const leftItems = topoNodes.slice(0, leftCount);
		const rightItems = topoNodes.slice(leftCount);
		const maxRows = Math.max(leftItems.length, rightItems.length);
		const padY = 24;
		const pitch = DESKTOP_CARD_H + DESKTOP_GAP;
		const height = Math.max(176, padY * 2 + maxRows * DESKTOP_CARD_H + (maxRows - 1) * DESKTOP_GAP);
		const cy = height / 2;
		const hubX = (DESKTOP_W - DESKTOP_HUB_W) / 2;
		const hubY = cy - DESKTOP_HUB_H / 2;
		const placements: DesktopPlacement[] = [];

		const leftTotalH = leftItems.length * DESKTOP_CARD_H + (leftItems.length - 1) * DESKTOP_GAP;
		const leftStartY = (height - leftTotalH) / 2;
		for (const [i, item] of leftItems.entries()) {
			const cardX = 24;
			const cardY = leftStartY + i * pitch;
			const portX = cardX + DESKTOP_CARD_W;
			const portY = cardY + DESKTOP_CARD_H / 2;
			const hubPortX = hubX;
			const spread = leftItems.length > 1 ? (i - (leftItems.length - 1) / 2) * 10 : 0;
			const hubPortY = cy + spread;
			const ctrl = (hubPortX - portX) * 0.52;
			const path = `M ${hubPortX} ${hubPortY} C ${hubPortX - ctrl} ${hubPortY}, ${portX + ctrl} ${portY}, ${portX} ${portY}`;
			placements.push({
				item,
				side: 'left',
				cardX,
				cardY,
				portX,
				portY,
				hubPortX,
				hubPortY,
				path
			});
		}

		const rightTotalH = rightItems.length * DESKTOP_CARD_H + (rightItems.length - 1) * DESKTOP_GAP;
		const rightStartY = (height - rightTotalH) / 2;
		for (const [i, item] of rightItems.entries()) {
			const cardX = DESKTOP_W - 24 - DESKTOP_CARD_W;
			const cardY = rightStartY + i * pitch;
			const portX = cardX;
			const portY = cardY + DESKTOP_CARD_H / 2;
			const hubPortX = hubX + DESKTOP_HUB_W;
			const spread = rightItems.length > 1 ? (i - (rightItems.length - 1) / 2) * 10 : 0;
			const hubPortY = cy + spread;
			const ctrl = (portX - hubPortX) * 0.52;
			const path = `M ${hubPortX} ${hubPortY} C ${hubPortX + ctrl} ${hubPortY}, ${portX - ctrl} ${portY}, ${portX} ${portY}`;
			placements.push({
				item,
				side: 'right',
				cardX,
				cardY,
				portX,
				portY,
				hubPortX,
				hubPortY,
				path
			});
		}

		return { height, hubX, hubY, placements };
	});

	const mobile = $derived.by(() => {
		const pitch = MOBILE_CARD_H + MOBILE_GAP;
		const placements: MobilePlacement[] = topoNodes.map((item, i) => {
			const cardY = MOBILE_START_Y + i * pitch;
			const portY = cardY + MOBILE_CARD_H / 2;
			const stemEnd = portY - 16;
			const path = `M ${MOBILE_RAIL_X} ${MOBILE_HUB_Y + MOBILE_HUB_H} L ${MOBILE_RAIL_X} ${stemEnd} C ${MOBILE_RAIL_X} ${portY - 2}, ${MOBILE_RAIL_X + 8} ${portY}, ${MOBILE_CARD_X} ${portY}`;
			return { item, cardY, portY, path };
		});
		const height =
			MOBILE_START_Y +
			topoNodes.length * MOBILE_CARD_H +
			Math.max(0, topoNodes.length - 1) * MOBILE_GAP +
			16;
		return { height, placements };
	});
</script>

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
		<!-- Desktop / tablet architectural hub-and-spoke view -->
		<svg
			class="topo-svg topo-desktop"
			viewBox="0 0 {DESKTOP_W} {desktop.height}"
			width="100%"
			aria-hidden="true"
		>
			<!-- Curved WSS bezier links -->
			{#each desktop.placements as p (p.item.node.id)}
				<g class="link-group state-{p.item.state}" style:--delay="-{p.item.delaySec}s">
					<path class="link-track" d={p.path} />
					{#if p.item.state === 'online' || p.item.state === 'draining' || p.item.state === 'updating'}
						<path class="link-flow" d={p.path} />
						<path class="link-pulse" d={p.path} pathLength="100" />
						<path class="link-pulse-core" d={p.path} pathLength="100" />
					{/if}
					<circle class="port-dot" cx={p.hubPortX} cy={p.hubPortY} r="3" />
					<circle class="port-dot" cx={p.portX} cy={p.portY} r="3.2" />
				</g>
			{/each}

			<!-- Central Controller hub -->
			<g transform="translate({desktop.hubX}, {desktop.hubY})">
				<rect class="hub-card" x="0" y="0" width={DESKTOP_HUB_W} height={DESKTOP_HUB_H} rx="12" />
				<rect class="hub-badge" x="14" y="16" width="28" height="28" rx="7" />
				<!-- Miniature Testlab monitor-beaker mark -->
				<g transform="translate(20, 22) scale(0.5)">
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
				<text class="hub-title" x="50" y="29">Controller</text>
				<text class="hub-sub" x="50" y="44">WSS hub</text>
				<line class="hub-rule" x1="14" y1="54" x2={DESKTOP_HUB_W - 14} y2="54" />
				<g transform="translate(20, 66)">
					<circle class="status-dot {summary.connected > 0 ? 'ok' : 'off'}" cx="0" cy="0" r="3.2" />
				</g>
				<text class="hub-meta" x="30" y="69">
					{summary.connected}/{nodes.length} online · {summary.activeVms} active
				</text>
			</g>

			<!-- Worker node cards -->
			{#each desktop.placements as p (p.item.node.id)}
				{@const n = p.item.node}
				{@const st = p.item.state}
				{@const metaText = `${p.item.providerLabel} · ${n.arch}`}
				{@const pillW = Math.min(134, Math.max(54, metaText.length * 6.0 + 14))}
				<g
					class="node-group state-{st}"
					style:--delay="-{p.item.delaySec}s"
					transform="translate({p.cardX}, {p.cardY})"
				>
					<rect
						class="node-card"
						x="0"
						y="0"
						width={DESKTOP_CARD_W}
						height={DESKTOP_CARD_H}
						rx="10"
					/>

					<!-- Status indicator -->
					<g transform="translate(18, 22)">
						{#if st === 'online'}
							<circle class="status-dot ok" cx="0" cy="0" r="3.8" />
						{:else if st === 'updating'}
							<circle class="status-ring-track" cx="0" cy="0" r="3.6" />
							<circle class="status-ring-arc topo-ring-spin" cx="0" cy="0" r="3.6" />
						{:else if st === 'draining'}
							<rect class="status-dot warn" x="-3.5" y="-3.5" width="2.5" height="7" rx="0.8" />
							<rect class="status-dot warn" x="1" y="-3.5" width="2.5" height="7" rx="0.8" />
						{:else}
							<rect class="status-dot err" x="-3.4" y="-3.4" width="6.8" height="6.8" rx="1.2" />
						{/if}
					</g>

					<text class="node-name" x="30" y="26">{clipLabel(n.name, 20)}</text>
					<text
						class="node-state-lbl state-lbl-{st}"
						x={DESKTOP_CARD_W - 12}
						y="25"
						text-anchor="end"
					>
						{stateLabel(st)}
					</text>

					<!-- Hypervisor + arch pill & VM count -->
					<rect class="meta-pill" x="12" y="38" width={pillW} height="18" rx="4.5" />
					<text class="meta-text" x="19" y="50.5">{clipLabel(metaText, 19)}</text>
					<text class="vm-count" x={DESKTOP_CARD_W - 12} y="50.5" text-anchor="end">
						{p.item.vmLabel}
					</text>

					<!-- Micro capacity bar for online/draining nodes -->
					{#if st !== 'offline' && p.item.ramPct > 0}
						<rect
							class="cap-track"
							x="12"
							y={DESKTOP_CARD_H - 6}
							width={DESKTOP_CARD_W - 24}
							height="2"
							rx="1"
						/>
						<rect
							class="cap-fill {p.item.ramPct >= 85 || st === 'draining' ? 'warn' : ''}"
							x="12"
							y={DESKTOP_CARD_H - 6}
							width={Math.max(4, ((DESKTOP_CARD_W - 24) * p.item.ramPct) / 100)}
							height="2"
							rx="1"
						/>
					{/if}
				</g>
			{/each}
		</svg>

		<!-- Mobile vertical trunk-and-branch view (< 640px) -->
		<svg
			class="topo-svg topo-mobile"
			viewBox="0 0 {MOBILE_W} {mobile.height}"
			width="100%"
			aria-hidden="true"
		>
			{#each mobile.placements as p (p.item.node.id)}
				<g class="link-group state-{p.item.state}" style:--delay="-{p.item.delaySec}s">
					<path class="link-track" d={p.path} />
					{#if p.item.state === 'online' || p.item.state === 'draining' || p.item.state === 'updating'}
						<path class="link-flow" d={p.path} />
						<path class="link-pulse" d={p.path} pathLength="100" />
						<path class="link-pulse-core" d={p.path} pathLength="100" />
					{/if}
					<circle class="port-dot" cx={MOBILE_CARD_X} cy={p.portY} r="3" />
				</g>
			{/each}

			<!-- Mobile top Controller hub -->
			<g transform="translate({MOBILE_HUB_X}, {MOBILE_HUB_Y})">
				<rect class="hub-card" x="0" y="0" width={MOBILE_HUB_W} height={MOBILE_HUB_H} rx="10" />
				<rect class="hub-badge" x="12" y="11" width="28" height="28" rx="7" />
				<g transform="translate(18, 17) scale(0.5)">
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

			<!-- Mobile worker cards -->
			{#each mobile.placements as p (p.item.node.id)}
				{@const n = p.item.node}
				{@const st = p.item.state}
				{@const metaText = `${p.item.providerLabel} · ${n.arch}`}
				{@const pillW = Math.min(144, Math.max(54, metaText.length * 6.0 + 14))}
				<g
					class="node-group state-{st}"
					style:--delay="-{p.item.delaySec}s"
					transform="translate({MOBILE_CARD_X}, {p.cardY})"
				>
					<rect class="node-card" x="0" y="0" width={MOBILE_CARD_W} height={MOBILE_CARD_H} rx="9" />

					<g transform="translate(18, 21)">
						{#if st === 'online'}
							<circle class="status-dot ok" cx="0" cy="0" r="3.6" />
						{:else if st === 'updating'}
							<circle class="status-ring-track" cx="0" cy="0" r="3.4" />
							<circle class="status-ring-arc topo-ring-spin" cx="0" cy="0" r="3.4" />
						{:else if st === 'draining'}
							<rect class="status-dot warn" x="-3.4" y="-3.4" width="2.4" height="6.8" rx="0.8" />
							<rect class="status-dot warn" x="1" y="-3.4" width="2.4" height="6.8" rx="0.8" />
						{:else}
							<rect class="status-dot err" x="-3.2" y="-3.2" width="6.4" height="6.4" rx="1.2" />
						{/if}
					</g>

					<text class="node-name" x="30" y="25">{clipLabel(n.name, 21)}</text>
					<text
						class="node-state-lbl state-lbl-{st}"
						x={MOBILE_CARD_W - 12}
						y="24"
						text-anchor="end"
					>
						{stateLabel(st)}
					</text>

					<rect class="meta-pill" x="12" y="36" width={pillW} height="18" rx="4.5" />
					<text class="meta-text" x="19" y="48.5">{clipLabel(metaText, 20)}</text>
					<text class="vm-count" x={MOBILE_CARD_W - 12} y="48.5" text-anchor="end">
						{p.item.vmLabel}
					</text>

					{#if st !== 'offline' && p.item.ramPct > 0}
						<rect
							class="cap-track"
							x="12"
							y={MOBILE_CARD_H - 5}
							width={MOBILE_CARD_W - 24}
							height="2"
							rx="1"
						/>
						<rect
							class="cap-fill {p.item.ramPct >= 85 || st === 'draining' ? 'warn' : ''}"
							x="12"
							y={MOBILE_CARD_H - 5}
							width={Math.max(4, ((MOBILE_CARD_W - 24) * p.item.ramPct) / 100)}
							height="2"
							rx="1"
						/>
					{/if}
				</g>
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
	}
	.topo-key {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		font-weight: 500;
	}
	.topo-key.ok :global(svg) {
		color: var(--status-running);
	}
	.topo-key.warn :global(svg) {
		color: var(--status-busy);
	}
	.topo-key.err :global(svg) {
		color: var(--status-error);
	}

	.topo-canvas {
		position: relative;
		overflow: hidden;
		background-color: color-mix(in srgb, var(--muted) 45%, var(--card));
		background-image:
			radial-gradient(
				ellipse 82% 78% at 50% 50%,
				transparent 45%,
				color-mix(in srgb, var(--card) 72%, transparent) 100%
			),
			radial-gradient(color-mix(in srgb, var(--foreground) 14%, transparent) 1px, transparent 1px);
		background-size:
			100% 100%,
			18px 18px;
		background-position:
			center,
			9px 9px;
		padding: 6px 8px;
		pointer-events: none;
		user-select: none;
	}

	.topo-svg {
		display: block;
		width: 100%;
		height: auto;
	}
	.topo-mobile {
		display: none;
	}
	@media (max-width: 639px) {
		.topo-desktop {
			display: none;
		}
		.topo-mobile {
			display: block;
		}
		.topo-head {
			padding: 14px 16px;
		}
		.topo-canvas {
			padding: 4px;
		}
	}

	/* Links & animated WSS packet flow */
	.link-track {
		fill: none;
		stroke: var(--border);
		stroke-width: 1.5;
	}
	.state-offline .link-track {
		stroke: var(--status-stopped);
		stroke-opacity: 0.42;
		stroke-dasharray: 4 5;
	}

	.link-flow {
		fill: none;
		stroke-width: 1.5;
		stroke-linecap: round;
		stroke-dasharray: 4 12;
	}
	.state-online .link-flow {
		stroke: var(--status-running);
		stroke-opacity: 0.45;
		animation: topo-dash 1.8s linear infinite;
		animation-delay: var(--delay, 0s);
	}
	.state-draining .link-flow {
		stroke: var(--status-busy);
		stroke-opacity: 0.45;
		animation: topo-dash 3.4s linear infinite;
		animation-delay: var(--delay, 0s);
	}
	.state-updating .link-flow {
		stroke: var(--status-busy);
		stroke-opacity: 0.65;
		animation: topo-dash 1.2s linear infinite;
		animation-delay: var(--delay, 0s);
	}

	.link-pulse {
		fill: none;
		stroke-width: 3;
		stroke-linecap: round;
		stroke-dasharray: 7 93;
		stroke-dashoffset: 100;
	}
	.state-online .link-pulse {
		stroke: var(--status-running);
		stroke-opacity: 0.9;
		animation: topo-packet 2.4s linear infinite;
		animation-delay: var(--delay, 0s);
	}
	.state-draining .link-pulse {
		stroke: var(--status-busy);
		stroke-opacity: 0.8;
		animation: topo-packet 4.4s linear infinite;
		animation-delay: var(--delay, 0s);
	}
	.state-updating .link-pulse {
		stroke: var(--status-busy);
		stroke-opacity: 0.92;
		animation: topo-packet 1.6s linear infinite;
		animation-delay: var(--delay, 0s);
	}

	.link-pulse-core {
		fill: none;
		stroke: var(--foreground);
		stroke-width: 1.4;
		stroke-linecap: round;
		stroke-dasharray: 2.2 97.8;
		stroke-dashoffset: 100;
	}
	.state-online .link-pulse-core {
		stroke-opacity: 0.85;
		animation: topo-packet 2.4s linear infinite;
		animation-delay: var(--delay, 0s);
	}
	.state-draining .link-pulse-core {
		stroke-opacity: 0.55;
		animation: topo-packet 4.4s linear infinite;
		animation-delay: var(--delay, 0s);
	}
	.state-updating .link-pulse-core {
		stroke-opacity: 0.85;
		animation: topo-packet 1.6s linear infinite;
		animation-delay: var(--delay, 0s);
	}

	.port-dot {
		fill: var(--card);
		stroke: var(--border);
		stroke-width: 1.5;
	}
	.state-online .port-dot,
	.port-dot.hub-port-ok {
		stroke: var(--status-running);
	}
	.state-draining .port-dot,
	.state-updating .port-dot {
		stroke: var(--status-busy);
	}
	.state-offline .port-dot {
		stroke: var(--status-stopped);
		opacity: 0.6;
	}

	/* Hub card */
	.hub-card {
		fill: var(--card);
		stroke: color-mix(in srgb, var(--foreground) 24%, var(--border));
		stroke-width: 1.25;
	}
	.hub-badge {
		fill: var(--muted);
		stroke: var(--border);
		stroke-width: 1;
	}
	.hub-title {
		font-family: var(--font-sans);
		font-size: 13px;
		font-weight: 600;
		fill: var(--foreground);
	}
	.hub-sub {
		font-family: var(--font-mono);
		font-size: 10.5px;
		fill: var(--muted-foreground);
	}
	.hub-rule {
		stroke: var(--border);
		stroke-width: 1;
	}
	.hub-meta {
		font-family: var(--font-mono);
		font-size: 10px;
		fill: var(--muted-foreground);
	}

	/* Worker node cards */
	.node-card {
		fill: var(--card);
		stroke: var(--border);
		stroke-width: 1.1;
	}
	.node-group.state-draining .node-card,
	.node-group.state-updating .node-card {
		stroke: color-mix(in srgb, var(--status-busy) 46%, var(--border));
	}
	.node-group.state-offline {
		opacity: 0.62;
	}
	.node-group.state-offline .node-card {
		fill: color-mix(in srgb, var(--muted) 40%, var(--card));
		stroke-dasharray: 4 3;
	}

	.node-name {
		font-family: var(--font-sans);
		font-size: 12.5px;
		font-weight: 600;
		fill: var(--foreground);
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

	.meta-pill {
		fill: var(--muted);
	}
	.meta-text {
		font-family: var(--font-mono);
		font-size: 10px;
		fill: var(--muted-foreground);
	}
	.vm-count {
		font-family: var(--font-mono);
		font-size: 10.5px;
		font-weight: 500;
		fill: var(--foreground);
	}
	.state-offline .vm-count {
		fill: var(--muted-foreground);
	}

	.cap-track {
		fill: var(--meter-track);
	}
	.cap-fill {
		fill: var(--meter-used);
	}
	.cap-fill.warn {
		fill: var(--status-busy);
	}

	/* Status dots */
	.status-dot.ok {
		fill: var(--status-running);
	}
	.status-dot.warn {
		fill: var(--status-busy);
	}
	.status-dot.err {
		fill: var(--status-error);
	}
	.status-dot.off {
		fill: var(--status-stopped);
	}
	.status-ring-track {
		fill: none;
		stroke: var(--status-busy);
		stroke-opacity: 0.24;
		stroke-width: 1.6;
	}
	.status-ring-arc {
		fill: none;
		stroke: var(--status-busy);
		stroke-width: 1.6;
		stroke-dasharray: 14 8;
		stroke-linecap: round;
	}
	.topo-ring-spin {
		animation: topo-ring-spin 0.9s linear infinite;
		transform-origin: center;
		transform-box: fill-box;
	}

	@keyframes topo-ring-spin {
		to {
			transform: rotate(360deg);
		}
	}

	@keyframes topo-dash {
		from {
			stroke-dashoffset: 16;
		}
		to {
			stroke-dashoffset: 0;
		}
	}

	@keyframes topo-packet {
		from {
			stroke-dashoffset: 100;
		}
		to {
			stroke-dashoffset: 0;
		}
	}

	@media (prefers-reduced-motion: reduce) {
		.state-online .link-flow,
		.state-draining .link-flow,
		.state-updating .link-flow,
		.state-online .link-pulse,
		.state-draining .link-pulse,
		.state-updating .link-pulse,
		.state-online .link-pulse-core,
		.state-draining .link-pulse-core,
		.state-updating .link-pulse-core,
		.topo-ring-spin {
			animation: none;
		}
		.state-online .link-pulse,
		.state-draining .link-pulse,
		.state-updating .link-pulse,
		.state-online .link-pulse-core,
		.state-draining .link-pulse-core,
		.state-updating .link-pulse-core {
			opacity: 0;
		}
		.state-online .link-flow {
			stroke-dasharray: none;
			stroke-opacity: 0.5;
		}
		.state-draining .link-flow,
		.state-updating .link-flow {
			stroke-dasharray: 5 4;
			stroke-opacity: 0.55;
		}
	}
</style>
