<script lang="ts">
	import { goto } from '$app/navigation';
	import { api, type Change } from '#lib/api.ts';
	import ApplyDialog from '#lib/ApplyDialog.svelte';
	import { config, fileHref } from '#lib/config.svelte.ts';
	import ConfigHead from '#lib/ConfigHead.svelte';
	import { live } from '#lib/live.svelte.ts';

	let path = $state('');

	$effect(() => {
		void live.reloads;
		config.load();
	});

	/** Who is editing each file. */
	let editing = $derived.by(() => {
		const m = new Map<string, string[]>();
		for (const l of config.overview?.locks ?? []) {
			const who = `${l.by || 'someone'} (${l.via === 'web' ? 'web UI' : l.via === 'cli' ? 'config edit' : l.via})`;
			m.set(l.path, [...(m.get(l.path) ?? []), who]);
		}
		return m;
	});

	let counts = $derived.by(() => {
		const c = new Map<string, number>();
		for (const o of config.objects) c.set(o.path, (c.get(o.path) ?? 0) + 1);
		return c;
	});

	function size(n: number) {
		return n < 1024 ? `${n} B` : `${(n / 1024).toFixed(1)} KiB`;
	}

	function create(event: SubmitEvent) {
		event.preventDefault();
		let p = path.trim().replace(/^\/+/, '');
		if (!p) return;
		if (!p.endsWith('.toml')) p += '.toml';
		goto(fileHref(p));
	}

	let error = $state<string | null>(null);

	async function download(muted: boolean) {
		error = null;
		try {
			const { name, blob } = await api.exportConfig(muted);
			const a = document.createElement('a');
			a.href = URL.createObjectURL(blob);
			a.download = name;
			a.click();
			URL.revokeObjectURL(a.href);
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
		}
	}

	let importing = $state(false);
	let zip = $state<FileList | null>(null);
	let replace = $state(false);
	let changes = $state<Change[] | null>(null);
	/** What the last import did or left out. */
	let note = $state<string | null>(null);

	async function upload(event: SubmitEvent) {
		event.preventDefault();
		const file = zip?.[0];
		if (!file) return;
		error = null;
		note = null;
		try {
			const r = await api.importConfig(file, replace);
			if (r.skipped.length) note = `Not config files, skipped: ${r.skipped.join(', ')}`;
			if (r.changes.length) changes = r.changes;
			else note = ['No changes.', note].filter(Boolean).join(' ');
		} catch (e) {
			error = e instanceof Error ? e.message : String(e);
		}
	}

	function imported(applied: boolean) {
		changes = null;
		if (!applied) return;
		importing = false;
		zip = null;
		replace = false;
		config.load();
	}
</script>

<div class="content">
	<div class="page-head">
		<h1>Files <span class="muted">{config.overview?.files.length ?? ''}</span></h1>
		<span class="head-actions">
			<button type="button" class="btn" onclick={() => download(false)}>Download</button>
			<button type="button" class="btn" title="All notify rules turned off in the copy" onclick={() => download(true)}>Download Muted</button>
			{#if config.writable}
				<button type="button" class="btn" aria-expanded={importing} onclick={() => (importing = !importing)}>Import</button>
				<form class="new" onsubmit={create}>
					<input class="mono" placeholder="path, e.g. hosts/db.toml" bind:value={path} aria-label="New file path" />
					<button type="submit" class="btn primary">New File</button>
				</form>
			{/if}
		</span>
	</div>
	<ConfigHead />
	{#if error}<p class="notice problem" role="alert">{error}</p>{/if}
	{#if note}<p class="notice" role="status">{note}</p>{/if}

	{#if importing}
		<section class="panel">
			<div class="panel-title">Import</div>
			<form class="import" onsubmit={upload}>
				<input type="file" accept=".zip,application/zip" required bind:files={zip} aria-label="Zip file" />
				<label><input type="checkbox" bind:checked={replace} /> Delete files that are not in the zip</label>
				<button type="submit" class="btn primary">Preview</button>
			</form>
		</section>
	{/if}

	{#if config.overview}
		<section class="panel">
			<div class="panel-title">
				<span class="mono">{config.overview.dir}</span>
				<span class="muted">mode: {config.overview.mode}</span>
			</div>
			<table class="grid">
				<thead>
					<tr>
						<th>File</th>
						<th>Objects</th>
						<th class="hide-narrow">Size</th>
						<th>Editing</th>
					</tr>
				</thead>
				<tbody>
					{#each config.overview.files as f (f.path)}
						<tr>
							<td><a class="mono" href={fileHref(f.path)}>{f.path}</a></td>
							<td>{counts.get(f.path) ?? 0}</td>
							<td class="hide-narrow nowrap">{size(f.size)}</td>
							<td class="editing">{editing.get(f.path)?.join(', ') ?? ''}</td>
						</tr>
					{:else}
						<tr><td colspan="4" class="empty">No files.</td></tr>
					{/each}
				</tbody>
			</table>
		</section>
	{/if}
</div>

<ApplyDialog
	{changes}
	title="Import"
	onclose={imported}
	onconflict={(c) => {
		changes = null;
		error = `${c.error}. Preview again.`;
	}}
/>

<style>
	.import {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 10px 16px;
		padding: 10px 12px;
	}

	.problem {
		border-color: var(--crit);
	}

	.editing {
		color: var(--unknown);
		font-weight: 600;
	}

	.new {
		display: flex;
		gap: 8px;
	}

	.new input {
		width: 260px;
		max-width: 100%;
	}
</style>
