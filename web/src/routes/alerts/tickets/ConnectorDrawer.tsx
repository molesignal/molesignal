import { useMutation, useQueryClient } from '@tanstack/react-query';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import * as ticketsApi from '@/api/tickets';
import type { TicketConnector, TicketSettings, TicketSystem } from '@/api/tickets';
import { toApiError } from '@/lib/http';
import { useActionAccess } from '@/product/actionAccess';
import { FormDrawer, FormField, FormInput, FormRadio, FormSection, FormSelect, FormSubmitFooter } from '@/shell/FormDrawer';
import { prioritiesOf, useImportance } from '@/shell/incident/Importance';
import { Checkbox } from '@/shell/ui/checkbox';
import { toast } from '@/shell/ui/sonner';
import type { Severity } from '@/types/alerting';

import { type PriorityFields, type SecretField, words } from './connectorFields';
import { GITHUB, GitHubFields } from './GitHubFields';
import { GITLAB, GitLabFields } from './GitLabFields';
import { JIRA, JiraFields } from './JiraFields';
import { LINEAR, LinearFields } from './LinearFields';
import { MEEGLE, MeegleFields } from './MeegleFields';
import { SERVICENOW, ServiceNowFields } from './ServiceNowFields';

export const CONNECTORS_KEY = ['ticket-connectors'];

const SEVERITIES: Severity[] = ['critical', 'error', 'warning', 'info'];

/** A new connector's settings, per system. */
const DEFAULTS = {
  jira: JIRA,
  servicenow: SERVICENOW,
  meegle: MEEGLE,
  github: GITHUB,
  gitlab: GITLAB,
  linear: LINEAR,
} satisfies Record<TicketSystem, TicketSettings>;

type SettingsBySystem = typeof DEFAULTS;

/** The order systems are offered in. */
const SYSTEMS: TicketSystem[] = ['jira', 'servicenow', 'meegle', 'github', 'gitlab', 'linear'];

/** A connector to Jira, ServiceNow, Meegle, GitHub, GitLab or Linear: where tickets go, how severities map, what follows the incident, and when tickets are made on their own. */
export function TicketConnectorDrawer({
  open,
  editing,
  onClose,
}: {
  open: boolean;
  editing: TicketConnector | null;
  onClose: () => void;
}) {
  const { t } = useTranslation('alerts');
  const levels = useImportance();
  const offered = prioritiesOf(levels);
  const queryClient = useQueryClient();
  const manageAccess = useActionAccess({ permission: 'incidents.ticket_connectors.manage' });
  const [system, setSystem] = React.useState<TicketSystem>('jira');
  const [name, setName] = React.useState('');
  const [settings, setSettings] = React.useState<SettingsBySystem>(DEFAULTS);
  const [secrets, setSecrets] = React.useState<Record<string, string>>({});
  const [comments, setComments] = React.useState({ acknowledged: true, resolved: true, notes: false });
  const [transitionOnResolve, setTransitionOnResolve] = React.useState(false);
  const [resolveWhenDone, setResolveWhenDone] = React.useState(false);
  const [onMajor, setOnMajor] = React.useState(false);
  const [autoEnabled, setAutoEnabled] = React.useState(false);
  const [autoSeverity, setAutoSeverity] = React.useState<Severity | ''>('critical');
  const [autoService, setAutoService] = React.useState('');

  React.useEffect(() => {
    if (!open) return;
    setSystem(editing?.system ?? 'jira');
    setName(editing?.name ?? '');
    setSettings(editing ? { ...DEFAULTS, [editing.system]: { ...DEFAULTS[editing.system], ...editing.settings } } : DEFAULTS);
    setSecrets({});
    setComments(editing?.comments ?? { acknowledged: true, resolved: true, notes: false });
    setTransitionOnResolve(editing?.transitionOnResolve ?? false);
    setResolveWhenDone(editing?.resolveIncidentWhenDone ?? false);
    setOnMajor(editing?.onMajorIncident ?? false);
    setAutoEnabled(editing?.auto.enabled ?? false);
    setAutoSeverity(editing?.auto.minSeverity ?? 'critical');
    setAutoService(editing?.auto.conditions.find((condition) => condition.key === 'service')?.values.join(', ') ?? '');
  }, [editing, open]);

  const isSet = (key: string) => editing?.secretsSet.includes(key) ?? false;
  const secretField: SecretField = (key, label, hint) => (
    <FormField label={label} {...(hint ? { hint } : {})} required={!isSet(key) && key !== 'webhookSecret'}>
      <FormInput
        type="password"
        value={secrets[key] ?? ''}
        onChange={(event) => setSecrets((current) => ({ ...current, [key]: event.target.value }))}
        placeholder={isSet(key) ? t('remediation.drawer.secret_kept') : ''}
      />
    </FormField>
  );

  const save = useMutation({
    mutationFn: () => {
      const services = words(autoService);
      const input: ticketsApi.TicketConnectorInput = {
        name: name.trim(),
        system,
        settings: settings[system],
        secrets,
        comments,
        transitionOnResolve: transitionOnResolve,
        resolveIncidentWhenDone: resolveWhenDone,
        auto: {
          enabled: autoEnabled,
          minSeverity: autoSeverity || null,
          conditions: services.length > 0 ? [{ key: 'service', operator: 'in', values: services }] : [],
        },
        onMajorIncident: onMajor,
        enabled: editing?.enabled ?? true,
      };
      return editing ? ticketsApi.updateConnector(editing.id, input) : ticketsApi.createConnector(input);
    },
    onSuccess: (saved) => {
      toast.success(t('tickets.saved', { name: saved.name }));
      void queryClient.invalidateQueries({ queryKey: CONNECTORS_KEY });
      onClose();
    },
    onError: (error) => toast.error(toApiError(error).message),
  });

  // An incident's priority is looked up first, its severity when it has none or the priority is not mapped.
  const priorityFields: PriorityFields = (priorities, onPriorities) => (
    <div className="flex flex-col gap-2" data-ticket-priorities>
      <div className="grid grid-cols-2 gap-2 sm:grid-cols-5">
        {offered.map((priority) => (
          <FormField key={priority} label={priority}>
            <FormInput
              value={priorities[priority] ?? ''}
              onChange={(event) => onPriorities({ ...priorities, [priority]: event.target.value })}
            />
          </FormField>
        ))}
      </div>
      <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
        {SEVERITIES.map((severity) => (
          <FormField key={severity} label={t(`history.severity.${severity}`)}>
            <FormInput
              value={priorities[severity] ?? ''}
              onChange={(event) => onPriorities({ ...priorities, [severity]: event.target.value })}
            />
          </FormField>
        ))}
      </div>
    </div>
  );

  const fieldProps = { secretField, priorityFields };
  const update =
    <K extends TicketSystem>(key: K) =>
    (next: SettingsBySystem[K]) =>
      setSettings((current) => ({ ...current, [key]: next }));
  const systemFields = {
    jira: <JiraFields value={settings.jira} onChange={update('jira')} {...fieldProps} />,
    servicenow: <ServiceNowFields value={settings.servicenow} onChange={update('servicenow')} {...fieldProps} />,
    meegle: <MeegleFields value={settings.meegle} onChange={update('meegle')} {...fieldProps} />,
    github: <GitHubFields value={settings.github} onChange={update('github')} {...fieldProps} />,
    gitlab: <GitLabFields value={settings.gitlab} onChange={update('gitlab')} {...fieldProps} />,
    linear: <LinearFields value={settings.linear} onChange={update('linear')} {...fieldProps} />,
  }[system];

  return (
    <FormDrawer
      open={open}
      onOpenChange={(next) => !next && onClose()}
      title={editing ? t('tickets.drawer.edit_title') : t('tickets.drawer.new_title')}
      subtitle={t('tickets.drawer.subtitle')}
      footer={
        <FormSubmitFooter
          formId="ticket-connector-form"
          busy={save.isPending}
          disabled={manageAccess.disabled}
          disabledReason={manageAccess.reason}
          onCancel={onClose}
          submitLabel={t('tickets.drawer.save')}
        />
      }
    >
      <form
        id="ticket-connector-form"
        data-ticket-drawer
        onSubmit={(event) => {
          event.preventDefault();
          save.mutate();
        }}
      >
        <FormSection title={t('tickets.drawer.identity')}>
          {!editing && (
            <FormRadio
              className="grid grid-cols-2 gap-1.5"
              value={system}
              onChange={setSystem}
              options={SYSTEMS.map((value) => ({
                value,
                label: t(`tickets.systems.${value}`),
                ...(value === 'meegle' ? { hint: t('tickets.drawer.meegle_hint') } : {}),
              }))}
            />
          )}
          <FormField label={t('tickets.drawer.name')} required>
            <FormInput value={name} onChange={(event) => setName(event.target.value)} required />
          </FormField>
        </FormSection>

        {systemFields}

        <FormSection title={t('tickets.drawer.follow')}>
          {(
            [
              ['acknowledged', comments.acknowledged],
              ['resolved', comments.resolved],
              ['notes', comments.notes],
            ] as const
          ).map(([key, checked]) => (
            <label key={key} className="flex min-h-9 items-center gap-2 rounded-md bg-[var(--control-surface)] px-2.5 py-2 font-sans text-sm text-tx-0">
              <Checkbox checked={checked} onCheckedChange={(next) => setComments((current) => ({ ...current, [key]: next === true }))} />
              <span>{t(`tickets.drawer.comments.${key}`)}</span>
            </label>
          ))}
          {(
            [
              ['transition_on_resolve', transitionOnResolve, setTransitionOnResolve],
              ['resolve_when_done', resolveWhenDone, setResolveWhenDone],
              ['on_major', onMajor, setOnMajor],
            ] as const
          ).map(([key, checked, setChecked]) => (
            <label key={key} className="flex min-h-9 items-center gap-2 rounded-md bg-[var(--control-surface)] px-2.5 py-2 font-sans text-sm text-tx-0">
              <Checkbox checked={checked} onCheckedChange={(next) => setChecked(next === true)} />
              <span>{t(`tickets.drawer.${key}`)}</span>
            </label>
          ))}
        </FormSection>

        <FormSection title={t('tickets.drawer.auto')} description={t('tickets.drawer.auto_hint')}>
          <label className="flex min-h-9 items-center gap-2 rounded-md bg-[var(--control-surface)] px-2.5 py-2 font-sans text-sm text-tx-0">
            <Checkbox checked={autoEnabled} onCheckedChange={(next) => setAutoEnabled(next === true)} />
            <span>{t('tickets.drawer.auto_enabled')}</span>
          </label>
          {autoEnabled && (
            <div className="grid grid-cols-2 gap-2">
              <FormField label={t('tickets.drawer.auto_severity')}>
                <FormSelect
                  value={autoSeverity}
                  onChange={(value) => setAutoSeverity(value as Severity | '')}
                  options={[
                    { value: '', label: t('routing.drawer.any_severity') },
                    ...SEVERITIES.map((severity) => ({ value: severity, label: t(`history.severity.${severity}`) })),
                  ]}
                />
              </FormField>
              <FormField label={t('tickets.drawer.auto_services')} hint={t('tickets.drawer.auto_services_hint')}>
                <FormInput value={autoService} onChange={(event) => setAutoService(event.target.value)} placeholder="checkout, payments" />
              </FormField>
            </div>
          )}
        </FormSection>
      </form>
    </FormDrawer>
  );
}
