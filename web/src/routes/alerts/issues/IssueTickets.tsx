import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import * as issuesApi from '@/api/issues';
import type { Issue } from '@/api/issues';
import * as ticketsApi from '@/api/tickets';
import { toApiError } from '@/lib/http';
import { useActionAccess } from '@/product/actionAccess';
import { ChromeButton } from '@/shell/chrome';
import { FittedSelect } from '@/shell/ui/fitted-select';
import { toast } from '@/shell/ui/sonner';

/** The tickets made for one issue, read when the row is opened, and making one in a connector it has none in. */
export function IssueTickets({ issue }: { issue: Issue }) {
  const { t } = useTranslation('alerts');
  const queryClient = useQueryClient();
  const access = useActionAccess({ permission: 'incidents.tickets.create' });
  const key = ['issue-tickets', issue.kind, issue.id];
  const tickets = useQuery({ queryKey: key, queryFn: () => issuesApi.issueTickets(issue), retry: false });
  const connectors = useQuery({ queryKey: ['ticket-connectors'], queryFn: ticketsApi.listConnectors, retry: false, staleTime: 60_000 });
  const used = new Set((tickets.data ?? []).map((ticket) => ticket.connectorId));
  const free = (connectors.data ?? []).filter((connector) => connector.enabled && !used.has(connector.id));
  const [connectorId, setConnectorId] = React.useState('');
  const chosen = free.find((connector) => connector.id === connectorId) ?? free[0];
  const create = useMutation({
    mutationFn: (id: string) => issuesApi.createIssueTicket(issue, id),
    onSuccess: (ticket) => {
      toast.success(t('tickets.incident.created', { key: ticket.externalKey }));
      void queryClient.invalidateQueries({ queryKey: key });
    },
    onError: (error) => toast.error(toApiError(error).message),
  });

  return (
    <div data-issue-tickets className="flex flex-wrap items-center gap-x-3 gap-y-1.5 text-xs text-tx-2">
      {(tickets.data ?? []).length === 0 ? (
        <span>{t('tickets.incident.none')}</span>
      ) : (
        (tickets.data ?? []).map((ticket) => (
          <a
            key={ticket.id}
            data-issue-ticket={ticket.externalKey}
            href={ticket.url}
            target="_blank"
            rel="noreferrer"
            className="font-mono text-[var(--blue-ink)] hover:underline"
          >
            {ticket.externalKey}
            {ticket.status && <span className="ml-1 font-sans text-tx-2">{ticket.status}</span>}
          </a>
        ))
      )}
      {chosen && (
        <span className="ml-auto flex items-center gap-1.5">
          {free.length > 1 && (
            <FittedSelect
              value={chosen.id}
              onValueChange={setConnectorId}
              options={free.map((connector) => ({ value: connector.id, label: connector.name }))}
              maxWidth={200}
              aria-label={t('tickets.incident.connector')}
            />
          )}
          <ChromeButton
            size="sm"
            disabled={access.disabled || create.isPending}
            disabledReason={access.reason}
            onClick={() => create.mutate(chosen.id)}
          >
            {free.length > 1 ? t('tickets.incident.create') : t('tickets.incident.create_in', { name: chosen.name })}
          </ChromeButton>
        </span>
      )}
    </div>
  );
}
