import { useEffect, useState } from 'react';
import { useLocale } from './LocaleProvider.jsx';

// Outputs a task saved with save_tensor. They are sealed to the owner's key, which never enters the
// browser: the console only names them and shows the command that fetches and opens one locally.
export function SavedOutputs({ taskId, api, token }) {
  const { t } = useLocale();
  const [outputs, setOutputs] = useState([]);

  useEffect(() => {
    let current = true;
    setOutputs([]);
    if (!taskId) return undefined;
    api('GET', `/api/tasks/${encodeURIComponent(taskId)}/outputs`, undefined, token)
      .then(({ ok, data }) => { if (current && ok && data.success) setOutputs(data.outputs ?? []); })
      .catch(() => {});
    return () => { current = false; };
  }, [taskId, api, token]);

  if (outputs.length === 0) return null;
  return (
    <section className="detail-pane" aria-label={t('Saved outputs')}>
      <h3>{t('Saved outputs')}</h3>
      <p className="form-note">{t('Run this where you keep the output key. The key is never sent to this console.')}</p>
      {outputs.map((output) => (
        <div key={output.name} className="space-y-1 text-xs">
          <span className="font-medium">{output.name} · {output.size_bytes} B</span>
          <pre>{`hivemind output fetch ${taskId} ${output.name} --key <key-file> --out ${output.name} --username <user> --password <password>`}</pre>
        </div>
      ))}
    </section>
  );
}
