import { useState, type SetStateAction } from 'react';
import { ArrowLeft, ArrowRight } from 'lucide-react';

export function RequestPagination({
  page,
  pageSize,
  displayedPage,
  total,
  loading,
  error,
  setPage,
  setPageSize,
}: {
  page: number;
  pageSize: number;
  displayedPage?: number;
  total: number;
  loading: boolean;
  error: boolean;
  setPage: (value: SetStateAction<number>) => void;
  setPageSize: (value: SetStateAction<number>) => void;
}) {
  const currentPage = displayedPage ?? page;
  const totalPages = Math.max(1, Math.ceil(total / pageSize));
  const [draft, setDraft] = useState<string | null>(null);

  return (
    <nav className="pagination" aria-label="请求记录分页">
      <label>
        <span className="visually-hidden">每页条数</span>
        <select
          aria-label="每页条数"
          value={pageSize}
          disabled={loading}
          onChange={(event) => {
            setPageSize(Number(event.target.value));
            setPage(1);
          }}
        >
          <option value={20}>20 条</option>
          <option value={50}>50 条</option>
          <option value={100}>100 条</option>
        </select>
      </label>
      <form
        className="request-page-jump"
        onSubmit={(event) => {
          event.preventDefault();
          if (draft !== null && Number(draft) !== currentPage) setPage(Number(draft));
          setDraft(null);
        }}
      >
        <input
          type="number"
          inputMode="numeric"
          enterKeyHint="go"
          aria-label="跳转到页码"
          title="输入页码，按回车跳转"
          min={1}
          max={totalPages}
          required
          disabled={loading || error || totalPages === 1}
          value={draft ?? currentPage}
          onFocus={(event) => event.currentTarget.select()}
          onChange={(event) => setDraft(event.target.value)}
          onBlur={() => setDraft(null)}
          onKeyDown={(event) => {
            if (event.key === 'Escape') event.currentTarget.blur();
          }}
        />
        <span aria-hidden="true">/ {totalPages}</span>
      </form>
      <span className="visually-hidden" aria-live="polite">
        第 {currentPage} / {totalPages} 页 · 共 {total} 条
      </span>
      <button
        className="button secondary"
        aria-label="上一页"
        title="上一页"
        disabled={page <= 1 || loading || !!error}
        onClick={() => setPage((p) => p - 1)}
      >
        <ArrowLeft size={15} aria-hidden="true" />
      </button>
      <button
        className="button secondary"
        aria-label="下一页"
        title="下一页"
        disabled={loading || !!error || page * pageSize >= total}
        onClick={() => setPage((p) => p + 1)}
      >
        <ArrowRight size={15} aria-hidden="true" />
      </button>
    </nav>
  );
}
