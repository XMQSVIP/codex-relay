import { useEffect, useRef, useState } from 'react';
import { Download, LoaderCircle } from 'lucide-react';
import { api, type ModelCatalog } from './api';
import { downloadJson } from './downloadJson';
import { useToast } from './Toast';
import './model-catalog.css';

export function ModelCatalogDownload({ token, allowed }: { token: string; allowed?: string[] }) {
  const notify = useToast();
  const request = useRef<AbortController | null>(null);
  const [pending, setPending] = useState(false);
  useEffect(() => () => request.current?.abort(), []);

  const download = async () => {
    if (request.current) return;
    const controller = new AbortController();
    request.current = controller;
    setPending(true);
    try {
      const catalog = await api<ModelCatalog>(
        token,
        '/model-catalog',
        undefined,
        controller.signal,
      );
      if (controller.signal.aborted) return;
      if (
        !Array.isArray(catalog?.models) ||
        !catalog.models.length ||
        catalog.models.some((item) => !item?.slug || !item.display_name || !item.base_instructions)
      ) {
        throw new Error('模型目录格式无效，请检查服务端 Codex 版本。');
      }
      const models = allowed?.length
        ? catalog.models.filter((item) => allowed.includes(item.slug))
        : catalog.models;
      if (!models.length)
        throw new Error('此密钥允许的模型均不在当前 Codex 模型目录中，无法生成文件。');
      downloadJson({ models }, 'models.json');
      notify(`已开始下载 models.json，包含 ${models.length} 个模型。`);
    } catch (cause) {
      if (!controller.signal.aborted)
        notify(cause instanceof Error ? cause.message : '下载模型列表失败，请重试。', 'error');
    } finally {
      request.current = null;
      if (!controller.signal.aborted) setPending(false);
    }
  };

  return (
    <div className="model-catalog">
      <div>
        <strong>Codex 模型目录{allowed?.length ? '（仅含此密钥允许的模型）' : ''}</strong>
        <p className="helper">
          将 <code>models.json</code> 放在 <code>config.toml</code> 同一目录，在配置文件顶部添加{' '}
          <code>model_catalog_json = "models.json"</code>。
        </p>
      </div>
      <button
        type="button"
        className="button secondary"
        onClick={() => void download()}
        disabled={pending}
      >
        {pending ? (
          <LoaderCircle className="spin" size={16} aria-hidden="true" />
        ) : (
          <Download size={16} aria-hidden="true" />
        )}
        {pending ? '正在读取目录…' : '下载模型列表'}
      </button>
    </div>
  );
}
