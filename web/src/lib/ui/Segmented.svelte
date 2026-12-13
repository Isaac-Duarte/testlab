<script lang="ts" generics="T extends string">
	// Segmented control: a group of toggle buttons (aria-pressed), one pressed at a time.
	let {
		value = $bindable(),
		options,
		label,
		wrap = false,
		onchange
	}: {
		value: T;
		options: { value: T; label: string; count?: number; badge?: string }[];
		label: string;
		wrap?: boolean;
		onchange?: (next: T) => void;
	} = $props();

	let groupEl = $state.raw<HTMLDivElement | null>(null);
	let pill = $state<{ left: number; top: number; width: number; height: number } | null>(null);
	let animate = $state(false);

	function measure(activeValue: T) {
		if (!groupEl) return;
		const idx = options.findIndex((o) => o.value === activeValue);
		const buttons = groupEl.querySelectorAll<HTMLButtonElement>('button');
		const active = idx >= 0 ? buttons[idx] : null;
		if (!active) {
			pill = null;
			return;
		}
		const next = {
			left: active.offsetLeft,
			top: active.offsetTop,
			width: active.offsetWidth,
			height: active.offsetHeight
		};
		if (next.width <= 0 || next.height <= 0) return;
		pill = next;
	}

	$effect(() => {
		const el = groupEl;
		const activeValue = value;
		const optionCount = options.length;
		const badgeKey = options.map((o) => `${o.value}:${o.label}:${o.badge ?? ''}`).join('|');
		void badgeKey;
		if (!el || optionCount === 0) {
			pill = null;
			return;
		}

		measure(activeValue);
		let raf = 0;
		if (!animate) {
			raf = requestAnimationFrame(() => {
				animate = true;
			});
		}

		let ro: ResizeObserver | undefined;
		if (typeof ResizeObserver !== 'undefined') {
			ro = new ResizeObserver(() => measure(activeValue));
			ro.observe(el);
			for (const btn of el.querySelectorAll<HTMLButtonElement>('button')) {
				ro.observe(btn);
			}
		}

		return () => {
			if (raf) cancelAnimationFrame(raf);
			ro?.disconnect();
		};
	});

	function select(next: T) {
		if (next === value) return;
		value = next;
		onchange?.(next);
	}
</script>

<div
	bind:this={groupEl}
	class="seg"
	class:wrap
	role="group"
	aria-label={label}
	data-glide={pill ? 'ready' : undefined}
>
	{#if pill}
		<span
			class="seg-pill"
			class:animated={animate}
			aria-hidden="true"
			style="width:{pill.width}px;height:{pill.height}px;transform:translate3d({pill.left}px,{pill.top}px,0)"
		></span>
	{/if}
	{#each options as o (o.value)}
		<button type="button" aria-pressed={value === o.value} onclick={() => select(o.value)}>
			{o.label}{#if o.badge}<span class="seg-badge">
					{o.badge}
				</span>{/if}{#if o.count !== undefined}<span class="count">{o.count}</span>{/if}
		</button>
	{/each}
</div>
