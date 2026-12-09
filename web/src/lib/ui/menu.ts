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
