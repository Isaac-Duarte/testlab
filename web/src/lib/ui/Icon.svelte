<script lang="ts" module>
	// Stroke icons on a 24px grid (the prototype's set). Decorative: always aria-hidden;
	// the button or link they sit in carries the words.
	export const ICONS = {
		machines: 'M5 4h14a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2ZM8 21h8M12 17v4',
		images: 'M12 3a9 9 0 1 1 0 18 9 9 0 0 1 0-18ZM12 9.5a2.5 2.5 0 1 1 0 5 2.5 2.5 0 0 1 0-5ZM16.5 7.5a6.5 6.5 0 0 1 1.6 3',
		help: 'M12 3a9 9 0 1 1 0 18 9 9 0 0 1 0-18ZM9.5 9.5a2.5 2.5 0 1 1 3.5 2.3c-.6.3-1 .9-1 1.6v.4M12 17h.01',
		agents: 'M7 4h10a3 3 0 0 1 3 3v10a3 3 0 0 1-3 3H7a3 3 0 0 1-3-3V7a3 3 0 0 1 3-3ZM12 7.5a2.5 2.5 0 1 1 0 5 2.5 2.5 0 0 1 0-5ZM8 16.5c.8-1.6 2.3-2.5 4-2.5s3.2.9 4 2.5',
		team: 'M9 5a3 3 0 1 1 0 6 3 3 0 0 1 0-6ZM3.5 19c.8-3 3-4.5 5.5-4.5s4.7 1.5 5.5 4.5M15.5 5.2a3 3 0 0 1 0 5.6M17.5 14.8c1.5.6 2.5 2 3 4.2',
		plus: 'M12 5v14M5 12h14',
		search: 'M11 4.5a6.5 6.5 0 1 1 0 13 6.5 6.5 0 0 1 0-13ZM16 16l4 4',
		play: 'M7 5l12 7-12 7Z',
		stop: 'M8 6h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2Z',
		desktop: 'M3 4h18v13H3ZM8 21h8M12 17v4',
		terminal: 'M5 7l5 5-5 5M12.5 17.5H19',
		trash: 'M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13',
		x: 'M6 6l12 12M18 6L6 18',
		check: 'M5 12.5l4.5 4.5L19 7.5',
		chevronRight: 'M9 6l6 6-6 6',
		chevronLeft: 'M15 6l-6 6 6 6',
		download: 'M12 4v11M7 10l5 5 5-5M5 20h14',
		upload: 'M12 16V5M7 10l5-5 5 5M5 19h14',
		info: 'M12 3a9 9 0 1 1 0 18 9 9 0 0 1 0-18ZM12 11v5M12 8h.01',
		warning: 'M12 4L2.5 20h19ZM12 10v4.5M12 17.5h.01',
		clock: 'M12 3a9 9 0 1 1 0 18 9 9 0 0 1 0-18ZM12 7v5l3 2',
		sun: 'M12 8a4 4 0 1 1 0 8 4 4 0 0 1 0-8ZM12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4',
		moon: 'M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5Z',
		refresh: 'M4 12a8 8 0 0 1 14-5.3M20 12a8 8 0 0 1-14 5.3M18 3v4h-4M6 21v-4h4',
		undo: 'M4 12a8 8 0 1 0 2.5-5.8M4 4v5h5',
		snapshot: 'M4 8h3l2-3h6l2 3h3v11H4ZM12 10.5a3 3 0 1 1 0 6 3 3 0 0 1 0-6Z',
		power: 'M12 3v8M7 6.3a7 7 0 1 0 10 0',
		keyboard: 'M4.5 6h15a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-15a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2ZM6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10',
		clipboard: 'M9 3h6a1 1 0 0 1 1 1v2a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1ZM8 5H6v16h12V5h-2',
		fit: 'M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7',
		fullscreen: 'M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5',
		unplug: 'M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0ZM12 17v4',
		shield: 'M12 3l7 3v5c0 4.5-3 8-7 10-4-2-7-5.5-7-10V6ZM9 12l2 2 4-4',
		eye: 'M2.5 12S6.5 5.5 12 5.5 21.5 12 21.5 12 17.5 18.5 12 18.5 2.5 12 2.5 12ZM12 9.5a2.5 2.5 0 1 1 0 5 2.5 2.5 0 0 1 0-5Z',
		more: 'M5 12h.01M12 12h.01M19 12h.01',
		restart: 'M20 12a8 8 0 1 1-2.3-5.6M20 4v4.5h-4.5',
		edit: 'M4 20h4L19 9l-4-4L4 16ZM13.5 6.5l4 4',
		lock: 'M7 11V8a5 5 0 0 1 10 0v3M5.5 11h13v9h-13Z',
		menu: 'M4 6h16M4 12h16M4 18h16',
		external: 'M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5',
		archive: 'M3.5 4.5h17v4h-17ZM5 8.5V19a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V8.5M10 12.5h4',
		drive: 'M4 13l2.5-7.5h11L20 13M4 13h16v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1ZM16.5 16h.01'
	} as const;
	export type IconName = keyof typeof ICONS;
</script>

<script lang="ts">
	let { name, size = 16, stroke = 2, class: cls = '' }: { name: IconName; size?: number; stroke?: number; class?: string } = $props();
</script>

<svg
	class={cls}
	width={size}
	height={size}
	viewBox="0 0 24 24"
	fill="none"
	stroke="currentColor"
	stroke-width={name === 'more' ? 3.4 : stroke}
	stroke-linecap="round"
	stroke-linejoin="round"
	aria-hidden="true"><path d={ICONS[name]}></path></svg
>
