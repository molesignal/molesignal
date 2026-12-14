import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { History, RotateCcw, X } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router-dom';

import {
  deletedKnowledgeFiles,
  knowledgeHistory,
  knowledgeRevision,
  type KnowledgeRevision,
  type KnowledgeScope,
  restoreKnowledgeRevision,
  scopeKey,
} from '@/api/agent/knowledge';
import { toApiError } from '@/lib/http';
import { formatMicrosActive } from '@/lib/time';
import { ProductState } from '@/product/states';
import { ChromeButton } from '@/shell/chrome';
import { cn } from '@/shell/lib/cn';
import { Sheet, SheetClose, SheetContent, SheetDescription, SheetTitle } from '@/shell/ui/sheet';
import { toast } from '@/shell/ui/sonner';
import { useUsers } from '@/shell/useUsers';

import { formatSize } from './KnowledgeView';

/**
 * The history of a knowledge file, or of the files deleted from a base: every
 * change with who made it, when, and in which Mole Agent chat; a revision opens
 * beside the list and is written back with Restore.
 */
export function RevisionHistory({
  scope,
  path,
  open,
  onOpenChange,
  canEdit,
  onRestored,
}: {
  scope: KnowledgeScope;
  /** The file; null lists the files deleted from the base. */
  path: string | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  canEdit: boolean;
  onRestored: (path: string) => void;
}) {
  const { t } = useTranslation('agent');
  const queryClient = useQueryClient();
  const [chosen, setChosen] = React.useState<string | null>(null);
  const list = useQuery({
    queryKey: ['agent', 'knowledge', scopeKey(scope), 'history', path ?? ':deleted'],
    queryFn: () => (path === null ? deletedKnowledgeFiles(scope) : knowledgeHistory(scope, path)),
    enabled: open,
    retry: false,
  });
  const revisions = React.useMemo(() => list.data ?? [], [list.data]);
  const selected = chosen ?? revisions[0]?.id ?? null;

  React.useEffect(() => {
    if (!open) setChosen(null);
  }, [open]);

  const restore = useMutation({
    mutationFn: (id: string) => restoreKnowledgeRevision(scope, id),
    onSuccess: async (restored) => {
      toast.success(t('knowledge.history.restored', { path: restored }));
      await queryClient.invalidateQueries({ queryKey: ['agent', 'knowledge'] });
      onOpenChange(false);
      onRestored(restored);
    },
    onError: (error) => toast.error(toApiError(error).message),
  });

  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent
        side="right"
        hideClose
        className="flex w-[880px] max-w-full flex-col gap-0 p-0"
        data-agent-knowledge-history={path ?? ':deleted'}
      >
        <div className="flex items-start gap-3 border-b border-bd-0 px-4 py-3">
          <div className="min-w-0 flex-1">
            <SheetTitle className="font-sans text-sm font-strong text-tx-0">
              {path === null ? t('knowledge.history.deleted_title') : t('knowledge.history.title')}
            </SheetTitle>
            <SheetDescription className="mt-0.5 truncate font-mono text-xs text-tx-2">
              {path ?? t('knowledge.history.deleted_description')}
            </SheetDescription>
          </div>
          <SheetClose asChild>
            <ChromeButton size="sm" aria-label={t('knowledge.history.close')} title={t('knowledge.history.close')}>
              <X className="h-3.5 w-3.5" />
            </ChromeButton>
          </SheetClose>
        </div>
        {list.isLoading ? (
          <ProductState variant="loading" />
        ) : list.isError ? (
          <ProductState variant="error" error={list.error} />
        ) : revisions.length === 0 ? (
          <p className="px-4 py-6 text-xs text-tx-3">
            {path === null ? t('knowledge.history.no_deleted') : t('knowledge.history.empty')}
          </p>
        ) : (
          <div className="flex min-h-0 flex-1">
            <ol className="w-[280px] shrink-0 overflow-auto border-r border-bd-0 p-2" aria-label={t('knowledge.history.list')}>
              {revisions.map((revision) => (
                <RevisionRow
                  key={revision.id}
                  revision={revision}
                  showPath={path === null}
                  active={revision.id === selected}
                  onSelect={() => setChosen(revision.id)}
                />
              ))}
            </ol>
            <div className="min-h-0 min-w-0 flex-1">
              {selected && (
                <RevisionContent
                  key={selected}
                  scope={scope}
                  id={selected}
                  canRestore={canEdit && (path === null || selected !== revisions[0]?.id)}
                  restoring={restore.isPending}
                  onRestore={() => restore.mutate(selected)}
                />
              )}
            </div>
          </div>
        )}
      </SheetContent>
    </Sheet>
  );
}

function RevisionRow({
  revision,
  showPath,
  active,
  onSelect,
}: {
  revision: KnowledgeRevision;
  showPath: boolean;
  active: boolean;
  onSelect: () => void;
}) {
  const { t } = useTranslation('agent');
  const { nameOf } = useUsers();
  return (
    <li>
      <button
        type="button"
        onClick={onSelect}
        aria-current={active ? 'true' : undefined}
        data-agent-knowledge-revision={revision.id}
        className={cn(
          'flex w-full flex-col gap-0.5 rounded-md px-2.5 py-2 text-left',
          active ? 'bg-bg-2' : 'hover:bg-bg-2',
        )}
      >
        <span className="flex items-center gap-2 text-xs">
          <span className="font-strong text-tx-0">{t(`knowledge.history.actions.${revision.action}`)}</span>
          <span className="type-micro text-tx-3">{formatMicrosActive(revision.createdAt)}</span>
        </span>
        {showPath && <span className="truncate font-mono text-xs text-tx-1">{revision.path}</span>}
        {revision.action === 'renamed' && revision.previousPath && (
          <span className="truncate type-micro text-tx-3">
            {t('knowledge.history.renamed_from', { path: revision.previousPath })}
          </span>
        )}
        <span className="type-micro text-tx-3">
          {revision.chatId
            ? t('knowledge.history.by_agent', { name: nameOf(revision.createdBy) })
            : nameOf(revision.createdBy)}
          {' · '}
          {formatSize(revision.sizeBytes)}
        </span>
      </button>
    </li>
  );
}

function RevisionContent({
  scope,
  id,
  canRestore,
  restoring,
  onRestore,
}: {
  scope: KnowledgeScope;
  id: string;
  canRestore: boolean;
  restoring: boolean;
  onRestore: () => void;
}) {
  const { t } = useTranslation('agent');
  const revision = useQuery({
    queryKey: ['agent', 'knowledge', scopeKey(scope), 'revision', id],
    queryFn: () => knowledgeRevision(scope, id),
    retry: false,
  });

  if (revision.isLoading) return <ProductState variant="loading" />;
  if (revision.isError) return <ProductState variant="error" error={revision.error} />;
  const data = revision.data;
  if (!data) return null;

  return (
    <div className="flex h-full min-h-0 flex-col" data-agent-knowledge-revision-content={id}>
      <div className="flex min-h-[44px] items-center gap-2 border-b border-bd-0 px-3 py-1.5">
        <History aria-hidden="true" className="h-3.5 w-3.5 shrink-0 text-tx-3" />
        <span className="min-w-0 flex-1 truncate type-micro text-tx-2">
          {data.action === 'deleted'
            ? t('knowledge.history.deleted_content')
            : t('knowledge.history.content_after')}
        </span>
        {data.chatId && (
          <Link
            to={`/agent/chat?chat=${encodeURIComponent(data.chatId)}`}
            className="type-micro text-indigo hover:underline"
          >
            {t('knowledge.history.open_chat')}
          </Link>
        )}
        {canRestore && (
          <ChromeButton size="sm" variant="primary" onClick={onRestore} disabled={restoring}>
            <RotateCcw className="h-3.5 w-3.5" />
            {t('knowledge.history.restore')}
          </ChromeButton>
        )}
      </div>
      <pre className="min-h-0 flex-1 overflow-auto whitespace-pre-wrap px-4 py-3 font-mono text-xs leading-5 text-tx-1 [overflow-wrap:anywhere]">
        {data.content ?? ''}
      </pre>
    </div>
  );
}
