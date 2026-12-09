import { Diamond, Triangle } from 'lucide-react';
import { useTranslation } from 'react-i18next';

import { cn } from '@/shell/lib/cn';

import type { Grade } from './model';

/**
 * The grade of a number said without its colour, for whoever cannot tell green from amber: a
 * triangle marks what needs improvement, a diamond what is poor, and a good number stands bare. A
 * screen reader hears the grade's word.
 */
export function GradeMark({ grade, className }: { grade: Grade; className?: string }) {
  const { t } = useTranslation('rum');
  const Shape = grade === 'poor' ? Diamond : grade === 'needs_improvement' ? Triangle : null;

  return (
    <>
      {Shape && (
        <Shape
          aria-hidden="true"
          data-rum-grade-mark={grade}
          className={cn('ml-1 inline-block size-[10px] shrink-0 fill-current align-[-0.5px]', className)}
        />
      )}
      <span className="sr-only">{` (${t(`overview.vitals.grade.${grade}`)})`}</span>
    </>
  );
}
