import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Braces, Plus, Search } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import { ConfirmDialog } from '@/admin/ConfirmDialog';
import * as promptsApi from '@/api/agent/prompts';
import { toApiError } from '@/lib/http';
import { useActionAccess } from '@/product/actionAccess';
import { ProductState } from '@/product/states';
import {
  FormDrawer,
  FormField,
  FormRow,
  FormSelect,
  FormTextarea,
} from '@/shell/FormDrawer';
import { JsonEditor } from '@/shell/JsonEditor';
import { cn } from '@/shell/lib/cn';
import { Facts } from '@/shell/readout/Facts';
import { Badge } from '@/shell/ui/badge';
import { Button } from '@/shell/ui/button';
import { Input } from '@/shell/ui/input';
import { toast } from '@/shell/ui/sonner';
import { Switch } from '@/shell/ui/switch';

import {
  effectivePromptIds,
  groupPromptsByPurpose,
  parsePromptSchema,
  promptTemplateVariables,
  unknownPromptVariables,
} from './model';
import { usePromotion } from './promotion/usePromotion';
import { PromptRow, type PromptRowAction } from './PromptRow';

type PromptEditorTarget =
  | { kind: 'create' }
  | { kind: 'view'; prompt: promptsApi.AgentPrompt }
  | { kind: 'edit'; prompt: promptsApi.AgentPrompt }
  | { kind: 'override'; prompt: promptsApi.AgentPrompt }
  | null;

const PURPOSES: promptsApi.PromptPurpose[] = [
  'system',
  'anomaly_analysis',
  'root_cause',
  'alert_explain',
  'query_generation',
  'evaluation',
];

export function PromptManagementPanel() {
  const { t } = useTranslation('agent');
  const queryClient = useQueryClient();
  const manageAccess = useActionAccess({ permission: 'agent.prompts.manage' });
  const [editor, setEditor] = React.useState<PromptEditorTarget>(null);
  const [search, setSearch] = React.useState('');
  const prompts = useQuery({
    queryKey: ['agent', 'prompts'],
    queryFn: promptsApi.list,
    retry: false,
  });
  // Setting a default goes through the organization's check (see ./promotion).
  const promotion = usePromotion(async () => {
    await queryClient.invalidateQueries({ queryKey: ['agent', 'prompts'] });
    toast.success(t('settings.prompts.messages.set_default'));
  });
  const rowAction = useMutation({
    mutationFn: async (action: Exclude<PromptRowAction, { kind: 'set_default' }>) => {
      if (action.kind === 'restore') {
        return promptsApi.restore(action.prompt.id);
      }
      await promptsApi.remove(action.prompt.id);
      return null;
    },
    onSuccess: async (_result, action) => {
      await queryClient.invalidateQueries({
        queryKey: ['agent', 'prompts'],
      });
      toast.success(t(`settings.prompts.messages.${action.kind}`));
    },
    onError: (error) => toast.error(toApiError(error).message),
  });
  // A prompt is deleted only after it is confirmed here.
  const [deleting, setDeleting] = React.useState<promptsApi.AgentPrompt | null>(null);

  if (prompts.isLoading) return <ProductState variant="loading" />;
  if (prompts.isError) {
    return <ProductState variant="error" error={prompts.error} />;
  }

  const rows = prompts.data ?? [];
  const normalizedSearch = search.trim().toLocaleLowerCase();
  const filtered = normalizedSearch
    ? rows.filter((prompt) =>
        [
          prompt.name,
          prompt.body,
          prompt.purpose,
          prompt.scope,
          prompt.builtinKey ?? '',
        ].some((value) => value.toLocaleLowerCase().includes(normalizedSearch)),
      )
    : rows;
  const effectiveIds = effectivePromptIds(rows);
  const groups = groupPromptsByPurpose(filtered);
  const customized = rows.filter((prompt) => prompt.scope !== 'builtin').length;

  const runAction = (action: PromptRowAction) => {
    if (action.kind === 'set_default') {
      promotion.request(action.prompt).catch((error) => toast.error(toApiError(error).message));
      return;
    }
    if (action.kind === 'delete') {
      setDeleting(action.prompt);
      return;
    }
    rowAction.mutate(action);
  };

  return (
    <>
      {/* The row of sections in the navigation names this one: it opens with what it holds. */}
      <section data-agent-settings-section className="min-w-0">
        <div className="flex min-h-[32px] flex-wrap items-center gap-x-4 gap-y-2 pb-[10px]">
          <h2 className="sr-only">{t('settings.prompts.title')}</h2>
          <p className="min-w-0 flex-1 font-sans text-xs leading-5 text-tx-2">
            {t('settings.prompts.description')}
          </p>
          <Button size="sm" disabled={manageAccess.disabled} onClick={() => setEditor({ kind: 'create' })}>
            <Plus /> {t('settings.prompts.create')}
          </Button>
        </div>

        {/* How many there are and the search through them, in one row: three cards for three
            figures stood between the section and its prompts. */}
        <div className="flex flex-wrap items-center gap-x-6 gap-y-2 border-y border-bd-0 py-[8px]">
          <Facts
            label={t('settings.prompts.title')}
            facts={[
              {
                key: 'total',
                label: t('settings.prompts.stats.total'),
                value: rows.length.toLocaleString(),
                hint: t('settings.prompts.stats.total_hint'),
              },
              {
                key: 'effective',
                label: t('settings.prompts.stats.effective'),
                value: effectiveIds.size.toLocaleString(),
                hint: t('settings.prompts.stats.effective_hint'),
              },
              {
                key: 'customized',
                label: t('settings.prompts.stats.customized'),
                value: customized.toLocaleString(),
                hint: t('settings.prompts.stats.customized_hint'),
              },
            ]}
          />
          <label className="relative ml-auto block w-full max-w-[360px]">
            <span className="sr-only">
              {t('settings.prompts.search_label')}
            </span>
            <Search className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-tx-3" />
            <Input
              value={search}
              onChange={(event) => setSearch(event.target.value)}
              placeholder={t('settings.prompts.search_placeholder')}
              className="h-8 bg-[var(--control-surface)] pl-9 text-xs shadow-none"
            />
          </label>
        </div>

        {groups.length ? (
          <div className="divide-y divide-bd-0">
            {groups.map((group) => (
              <section key={group.purpose}>
                <div className="flex items-center gap-3 bg-bg-2 px-4 py-2.5">
                  <Braces className="h-4 w-4 text-tx-3" />
                  <div className="min-w-0 flex-1">
                    <h3 className="text-sm font-strong text-tx-1">
                      {t(`settings.prompts.purposes.${group.purpose}.title`)}
                    </h3>
                    <p className="mt-0.5 text-xs text-tx-3">
                      {t(
                        `settings.prompts.purposes.${group.purpose}.description`,
                      )}
                    </p>
                  </div>
                  <Badge variant="outline">{group.prompts.length}</Badge>
                </div>
                <div className="divide-y divide-bd-0">
                  {group.prompts.map((prompt) => (
                    <PromptRow
                      key={prompt.id}
                      prompt={prompt}
                      effective={effectiveIds.has(prompt.id)}
                      canManage={manageAccess.allowed}
                      busy={
                        (rowAction.isPending &&
                          rowAction.variables?.prompt.id === prompt.id) ||
                        promotion.busyId === prompt.id
                      }
                      onView={() => setEditor({ kind: 'view', prompt })}
                      onEdit={() => setEditor({ kind: 'edit', prompt })}
                      onOverride={() =>
                        setEditor({ kind: 'override', prompt })
                      }
                      onAction={runAction}
                    />
                  ))}
                </div>
              </section>
            ))}
          </div>
        ) : (
          <ProductState
            variant="empty"
            compact
            title={t(
              normalizedSearch
                ? 'settings.prompts.empty_filter'
                : 'settings.prompts.empty_title',
            )}
            description={
              normalizedSearch
                ? t('settings.prompts.empty_filter_description')
                : t('settings.prompts.empty_description')
            }
          />
        )}
      </section>
      <PromptEditorDrawer
        target={editor}
        onClose={() => setEditor(null)}
        onMakeDefault={(prompt) =>
          promotion.request(prompt).catch((error) => toast.error(toApiError(error).message))
        }
      />
      {promotion.dialog}
      <ConfirmDialog
        open={deleting !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        title={t('settings.prompts.delete_confirm_title', { name: deleting?.name ?? '' })}
        description={t('settings.prompts.delete_confirm', { name: deleting?.name ?? '' })}
        confirmLabel={t('settings.prompts.delete_action')}
        destructive
        busy={rowAction.isPending}
        onConfirm={() => {
          if (!deleting) return;
          rowAction.mutate({ kind: 'delete', prompt: deleting }, { onSettled: () => setDeleting(null) });
        }}
      />
    </>
  );
}

interface PromptDraft {
  scope: 'org' | 'user';
  purpose: promptsApi.PromptPurpose;
  name: string;
  body: string;
  schemaSource: string;
  enabled: boolean;
  makeDefault: boolean;
}

/**
 * What the editor opens with. A version made from another prompt starts under that prompt's name
 * with what it is to it, an override or a copy, in the language the page is read in.
 */
function draftFor(
  target: Exclude<PromptEditorTarget, null>,
  derivedName: (kind: 'override' | 'copy', name: string) => string,
): PromptDraft {
  if (target.kind === 'create') {
    return {
      scope: 'org',
      purpose: 'system',
      name: '',
      body: '',
      schemaSource: JSON.stringify(
        { type: 'object', properties: {} },
        null,
        2,
      ),
      enabled: true,
      makeDefault: false,
    };
  }
  const source = target.prompt;
  return {
    scope: target.kind === 'override' ? 'org' : source.scope === 'user' ? 'user' : 'org',
    purpose: source.purpose,
    name:
      target.kind === 'override'
        ? derivedName(source.scope === 'builtin' ? 'override' : 'copy', source.name)
        : source.name,
    body: source.body,
    schemaSource: JSON.stringify(source.variablesSchema, null, 2),
    enabled: source.enabled,
    makeDefault: target.kind === 'override' ? true : source.isDefault,
  };
}

function PromptEditorDrawer({
  target,
  onClose,
  onMakeDefault,
}: {
  target: PromptEditorTarget;
  onClose: () => void;
  /** Set a saved prompt as the default, through the organization's check. */
  onMakeDefault: (prompt: promptsApi.AgentPrompt) => void;
}) {
  const { t } = useTranslation('agent');
  const queryClient = useQueryClient();
  const [draft, setDraft] = React.useState<PromptDraft | null>(null);
  const [formError, setFormError] = React.useState('');

  React.useEffect(() => {
    setDraft(
      target
        ? draftFor(target, (kind, name) => t(`settings.prompts.derived_name.${kind}`, { name }))
        : null,
    );
    setFormError('');
    // The draft is made when the editor opens, not again when the language changes under it.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [target]);

  const save = useMutation({
    mutationFn: async () => {
      if (!target || !draft) return null;
      const name = draft.name.trim();
      const body = draft.body.trim();
      if (!name || !body) {
        throw new Error(t('settings.prompts.validation.required'));
      }
      const parsed = parsePromptSchema(draft.schemaSource);
      if (!parsed.ok) {
        throw new Error(
          parsed.message === 'schema_object_required' ||
            parsed.message === 'schema_properties_required'
            ? t(`settings.prompts.validation.${parsed.message}`)
            : t('settings.prompts.validation.invalid_schema', {
                message: parsed.message,
              }),
        );
      }
      const unknown = unknownPromptVariables(body, parsed.variables);
      if (unknown.length > 0) {
        throw new Error(
          t('settings.prompts.validation.unknown_variables', {
            variables: unknown.join(', '),
          }),
        );
      }

      let saved: promptsApi.AgentPrompt;
      if (target.kind === 'edit') {
        saved = await promptsApi.update(target.prompt.id, {
          name,
          body,
          variablesSchema: parsed.schema,
          enabled: draft.enabled,
        });
      } else {
        const source =
          target.kind === 'override' ? target.prompt : undefined;
        saved = await promptsApi.create({
          scope: draft.scope,
          purpose: draft.purpose,
          name,
          body,
          variablesSchema: parsed.schema,
          enabled: draft.enabled,
          ...(source?.builtinKey
            ? { builtinKey: source.builtinKey }
            : {}),
          ...(source ? { parentId: source.id } : {}),
        });
      }
      return { saved, makeDefault: draft.makeDefault && !saved.isDefault };
    },
    onSuccess: async (result) => {
      if (!result) return;
      await queryClient.invalidateQueries({
        queryKey: ['agent', 'prompts'],
      });
      toast.success(
        t(
          target?.kind === 'edit'
            ? 'settings.prompts.messages.updated'
            : 'settings.prompts.messages.created',
        ),
      );
      onClose();
      if (result.makeDefault) onMakeDefault(result.saved);
    },
    onError: (error) => setFormError(toApiError(error).message),
  });

  if (!target || !draft) return null;
  const readOnly = target.kind === 'view';
  const source = target.kind === 'create' ? null : target.prompt;
  const schema = parsePromptSchema(draft.schemaSource);
  const declaredVariables = schema.ok ? schema.variables : [];
  const referencedVariables = promptTemplateVariables(draft.body);
  const unknownVariables = schema.ok
    ? unknownPromptVariables(draft.body, declaredVariables)
    : [];
  const title = readOnly
    ? t('settings.prompts.editor.view_title')
    : target.kind === 'edit'
      ? t('settings.prompts.editor.edit_title')
      : target.kind === 'override'
        ? t('settings.prompts.editor.override_title')
        : t('settings.prompts.editor.create_title');

  return (
    <FormDrawer
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title={title}
      subtitle={t('settings.prompts.editor.description')}
      width={820}
      footer={
        readOnly ? (
          <Button variant="outline" onClick={onClose}>
            {t('common.close')}
          </Button>
        ) : (
          <>
            <Button variant="outline" onClick={onClose}>
              {t('common.cancel')}
            </Button>
            <Button
              onClick={() => save.mutate()}
              disabled={save.isPending}
            >
              {save.isPending ? t('common.saving') : t('common.save')}
            </Button>
          </>
        )
      }
    >
      <div className="flex flex-col gap-6">
        {source && (
          <div className="rounded-md border border-bd-0 bg-bg-2 px-3 py-2.5 text-xs text-tx-2">
            <span className="font-strong text-tx-1">
              {t('settings.prompts.editor.source')}:
            </span>{' '}
            {source.name} · {t(`settings.prompts.scopes.${source.scope}`)} ·{' '}
            {t('settings.prompts.version', { version: source.version })}
          </div>
        )}

        <FormRow className="max-sm:grid-cols-1">
          <FormField label={t('settings.prompts.fields.scope')} required>
            <FormSelect
              value={draft.scope}
              onChange={(scope) =>
                setDraft((current) =>
                  current
                    ? { ...current, scope: scope as 'org' | 'user' }
                    : current,
                )
              }
              disabled={readOnly || target.kind === 'edit'}
              options={[
                {
                  value: 'org',
                  label: t('settings.prompts.scopes.org'),
                },
                {
                  value: 'user',
                  label: t('settings.prompts.scopes.user'),
                },
              ]}
            />
          </FormField>
          <FormField label={t('settings.prompts.fields.purpose')} required>
            <FormSelect
              value={draft.purpose}
              onChange={(purpose) =>
                setDraft((current) =>
                  current
                    ? {
                        ...current,
                        purpose: purpose as promptsApi.PromptPurpose,
                      }
                    : current,
                )
              }
              disabled={
                readOnly ||
                target.kind === 'edit' ||
                target.kind === 'override'
              }
              options={PURPOSES.map((purpose) => ({
                value: purpose,
                label: t(`settings.prompts.purposes.${purpose}.title`),
              }))}
            />
          </FormField>
        </FormRow>

        <FormField label={t('settings.prompts.fields.name')} required>
          <input
            value={draft.name}
            onChange={(event) =>
              setDraft((current) =>
                current ? { ...current, name: event.target.value } : current,
              )
            }
            readOnly={readOnly}
            placeholder={t('settings.prompts.name_placeholder')}
            className="h-9 w-full rounded-md border border-bd-1 bg-[var(--control-surface)] px-3 text-sm text-tx-0 placeholder:text-tx-3 focus:outline-none read-only:cursor-default read-only:opacity-75"
          />
        </FormField>

        <FormField
          label={t('settings.prompts.fields.body')}
          hint={t('settings.prompts.body_hint')}
          required
        >
          <FormTextarea
            value={draft.body}
            onChange={(event) =>
              setDraft((current) =>
                current ? { ...current, body: event.target.value } : current,
              )
            }
            readOnly={readOnly}
            spellCheck={false}
            className="min-h-72 resize-y font-mono text-xs leading-6"
          />
        </FormField>

        <div>
          <div className="text-xs font-strong text-tx-1">
            {t('settings.prompts.variables.title')}
          </div>
          <p className="mt-1 text-xs leading-5 text-tx-3">
            {t('settings.prompts.variables.description')}
          </p>
          <div className="mt-2 flex min-h-8 flex-wrap items-center gap-1.5">
            {referencedVariables.length ? (
              referencedVariables.map((variable) => (
                <Badge
                  key={variable}
                  variant="outline"
                  className={cn(
                    'font-mono',
                    unknownVariables.includes(variable) &&
                      'border-red/40 text-red',
                  )}
                >
                  {`{{ ${variable} }}`}
                </Badge>
              ))
            ) : (
              <span className="text-xs text-tx-3">
                {t('settings.prompts.variables.none')}
              </span>
            )}
          </div>
        </div>

        <FormField
          label={t('settings.prompts.fields.schema')}
          hint={t('settings.prompts.schema_hint')}
          required
        >
          <JsonEditor
            value={draft.schemaSource}
            onChange={(schemaSource) =>
              setDraft((current) =>
                current ? { ...current, schemaSource } : current,
              )
            }
            readOnly={readOnly}
            ariaLabel={t('settings.prompts.fields.schema')}
            minHeight={176}
            maxHeight={480}
          />
        </FormField>

        {!readOnly && (
          <div className="divide-y divide-bd-0 overflow-hidden rounded-md border border-bd-0">
            <PromptSwitchRow
              label={t('settings.prompts.fields.enabled')}
              description={t('settings.prompts.enabled_hint')}
              checked={draft.enabled}
              onCheckedChange={(enabled) =>
                setDraft((current) =>
                  current ? { ...current, enabled } : current,
                )
              }
            />
            <PromptSwitchRow
              label={t('settings.prompts.fields.default')}
              description={t('settings.prompts.default_hint')}
              checked={draft.makeDefault}
              onCheckedChange={(makeDefault) =>
                setDraft((current) =>
                  current ? { ...current, makeDefault } : current,
                )
              }
            />
          </div>
        )}

        {formError && (
          <div
            role="alert"
            className="rounded-md border border-red/30 bg-red/5 px-3 py-2.5 text-sm text-red"
          >
            {formError}
          </div>
        )}
      </div>
    </FormDrawer>
  );
}

function PromptSwitchRow({
  label,
  description,
  checked,
  onCheckedChange,
}: {
  label: string;
  description: string;
  checked: boolean;
  onCheckedChange: (checked: boolean) => void;
}) {
  return (
    <label className="flex min-h-14 cursor-pointer items-center gap-4 bg-bg-2 px-3 py-2.5">
      <span className="min-w-0 flex-1">
        <span className="block text-sm font-strong text-tx-1">{label}</span>
        <span className="mt-0.5 block text-xs leading-5 text-tx-3">
          {description}
        </span>
      </span>
      <Switch checked={checked} onCheckedChange={onCheckedChange} />
    </label>
  );
}
