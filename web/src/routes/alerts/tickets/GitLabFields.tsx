import { useTranslation } from 'react-i18next';

import type { GitLabSettings } from '@/api/tickets';
import { FormField, FormGroup, FormInput, FormRadio, FormSection } from '@/shell/FormDrawer';

import { type SystemFieldsProps, words } from './connectorFields';

export const GITLAB: GitLabSettings = {
  siteUrl: 'https://gitlab.com',
  project: '',
  issueType: 'incident',
  labels: [],
  priorities: {},
};

/** Which project a GitLab connector opens issues or incidents in, and with which labels. */
export function GitLabFields({ value, onChange, secretField, priorityFields }: SystemFieldsProps<GitLabSettings>) {
  const { t } = useTranslation('alerts');

  return (
    <FormSection title={t('tickets.drawer.gitlab')}>
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.site_url')} hint={t('tickets.drawer.gitlab_site_hint')} required>
          <FormInput value={value.siteUrl} onChange={(event) => onChange({ ...value, siteUrl: event.target.value })} />
        </FormField>
        <FormField label={t('tickets.drawer.project')} hint={t('tickets.drawer.project_hint')} required>
          <FormInput
            value={value.project}
            onChange={(event) => onChange({ ...value, project: event.target.value })}
            placeholder="platform/ops"
          />
        </FormField>
      </div>
      {secretField('apiToken', t('tickets.drawer.access_token'), t('tickets.drawer.gitlab_token_hint'))}
      <FormGroup label={t('tickets.drawer.gitlab_issue_type')}>
        <FormRadio
          className="grid grid-cols-2 gap-1.5"
          value={value.issueType}
          onChange={(issueType) => onChange({ ...value, issueType })}
          options={[
            { value: 'incident', label: t('tickets.drawer.gitlab_incident'), hint: t('tickets.drawer.gitlab_incident_hint') },
            { value: 'issue', label: t('tickets.drawer.gitlab_issue') },
          ]}
        />
      </FormGroup>
      <FormField label={t('tickets.drawer.labels')} hint={t('tickets.drawer.labels_hint_created')}>
        <FormInput
          value={value.labels.join(', ')}
          onChange={(event) => onChange({ ...value, labels: words(event.target.value) })}
          placeholder="incident, on-call"
        />
      </FormField>
      <FormField label={t('tickets.drawer.priorities')} hint={t('tickets.drawer.priorities_hint_labels')}>
        {priorityFields(value.priorities, (priorities) => onChange({ ...value, priorities }))}
      </FormField>
    </FormSection>
  );
}
