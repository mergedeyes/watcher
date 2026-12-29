<!-- The notification log: who got what, over which channel, and whether it arrived. Newest first. -->
<script lang="ts">
	import { hostHref, serviceHref, type SentNotification } from './api.ts';
	import { datetime } from './format.ts';
	import Status from './Status.svelte';

	interface Props {
		notifications: SentNotification[];
		showHost?: boolean;
		showService?: boolean;
		empty?: string;
	}

	let { notifications, showHost = false, showService = false, empty = 'No notifications.' }: Props = $props();

	const KIND = {
		problem: 'PROBLEM',
		recovery: 'RECOVERY',
		flappingstart: 'FLAPPINGSTART',
		flappingstop: 'FLAPPINGSTOP',
		downtimestart: 'DOWNTIMESTART',
		downtimeend: 'DOWNTIMEEND'
	} as const;
</script>

{#if notifications.length === 0}
	<div class="empty">{empty}</div>
{:else}
	<table class="grid">
		<thead>
			<tr>
				<th>Time</th>
				<th>Type</th>
				{#if showHost}<th>Host</th>{/if}
				{#if showService}<th>Service</th>{/if}
				<th>Status</th>
				<th>Contact</th>
				<th class="hide-narrow">Channel</th>
				<th>Result</th>
			</tr>
		</thead>
		<tbody>
			{#each notifications as n, i (i)}
				<tr>
					<td class="nowrap">{datetime(n.ts)}</td>
					<td class="nowrap">
						{KIND[n.kind]}{#if n.repeat}<span class="tag" title="Sent again while open: a repeat or an escalation">again</span>{/if}
					</td>
					{#if showHost}<td class="nowrap"><a href={hostHref(n.host)}>{n.host}</a></td>{/if}
					{#if showService}
						<td class="nowrap">
							{#if n.host_check}<span class="muted">{n.service}</span>{:else}<a href={serviceHref(n.host, n.service)}>{n.service}</a>{/if}
						</td>
					{/if}
					<td class="nowrap"><Status state={n.state} /></td>
					<td class="nowrap"><a href="/notifications?contact={encodeURIComponent(n.contact)}&since=" title="All notifications to {n.contact}">{n.contact}</a></td>
					<td class="nowrap hide-narrow">{n.channel || '–'}</td>
					<td class="info result">
						{#if n.error}<span class="failed">FAILED</span> {n.error}{:else}<span class="sent">SENT</span>{/if}
					</td>
				</tr>
			{/each}
		</tbody>
	</table>
{/if}

<style>
	/* On a phone the table scrolls; without this, a long error would be
	   squeezed into a column a few letters wide. */
	.result {
		min-width: 220px;
	}

	.tag {
		margin-left: 4px;
	}

	.sent {
		color: var(--ok);
		font-weight: 600;
	}

	.failed {
		color: var(--crit);
		font-weight: 600;
	}
</style>
