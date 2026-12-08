<script lang="ts" module>
	export interface MenuItem {
		label: string;
		/** Small grey text on the right, e.g. "when Stop hangs". */
		aside?: string;
		red?: boolean;
		disabled?: boolean;
		/** Separator above this item. */
		sep?: boolean;
		run: () => void;
	}
</script>

<script lang="ts">
	// "More actions" menu on Bits UI DropdownMenu: arrow keys, typeahead, Escape, focus return.
	import { DropdownMenu } from 'bits-ui';
	import Icon from './Icon.svelte';

	let { label, items, size = 'md' }: { label: string; items: MenuItem[]; size?: 'sm' | 'md' } = $props();
</script>

<DropdownMenu.Root>
	<DropdownMenu.Trigger class="btn btn-gh btn-icon {size === 'sm' ? 'btn-sm' : ''}" aria-label={label} title={label}>
		<Icon name="more" size={size === 'sm' ? 16 : 18} />
	</DropdownMenu.Trigger>
	<DropdownMenu.Portal>
		<DropdownMenu.Content class="menu" align="end" sideOffset={6}>
			{#each items as item (item.label)}
				{#if item.sep}<DropdownMenu.Separator class="menu-sep" />{/if}
				<DropdownMenu.Item class="menu-item {item.red ? 'red' : ''}" disabled={item.disabled} onSelect={item.run}>
					{item.label}
					{#if item.aside}<span class="aside">{item.aside}</span>{/if}
				</DropdownMenu.Item>
			{/each}
		</DropdownMenu.Content>
	</DropdownMenu.Portal>
</DropdownMenu.Root>
