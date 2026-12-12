// Trigger a browser download of a UTF-8 text file and release the temporary object URL.

export function downloadTextFile(
	filename: string,
	content: string,
	mime = 'text/plain;charset=utf-8'
): void {
	const url = URL.createObjectURL(new Blob([content], { type: mime }));
	const link = Object.assign(document.createElement('a'), { href: url, download: filename });
	link.click();
	URL.revokeObjectURL(url);
}
