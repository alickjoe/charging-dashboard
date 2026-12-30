import { useCallback, useEffect, useRef, useState } from 'react';
import type { ReactNode } from 'react';
import { Alert, Button, Modal, Space, Spin, Tag, Typography } from 'antd';
import { CopyOutlined, GithubOutlined, ReloadOutlined } from '@ant-design/icons';
import { useTranslation } from 'react-i18next';
import type { TFunction } from 'i18next';
import { apiErrorMessage, cancelCopilotLogin, fetchCopilotLoginStatus, startCopilotLogin } from '../api/llm';
import type { CopilotLoginStart, CopilotLoginStatus, CopilotModel } from '../types';

const { Text, Title } = Typography;
const POLL_MS = 2000;

export interface CopilotLoginResult extends CopilotLoginStatus {
  login_id: string;
}

interface Props {
  open: boolean;
  onCancel: () => void;
  onReady: (result: CopilotLoginResult) => void;
}

/** GitHub device-flow sign-in: shows the user code and waits for authorization. */
export function CopilotLoginModal({ open, onCancel, onReady }: Props) {
  const { t } = useTranslation();
  const [start, setStart] = useState<CopilotLoginStart | null>(null);
  const [status, setStatus] = useState<CopilotLoginStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const loginRef = useRef<string | null>(null);
  const finishedRef = useRef(false);

  const begin = useCallback(async () => {
    setStart(null);
    setStatus(null);
    setError(null);
    setCopied(false);
    finishedRef.current = false;
    try {
      const res = await startCopilotLogin();
      loginRef.current = res.login_id;
      setStart(res);
    } catch (err) {
      setError(apiErrorMessage(err, t('llm.copilot.loginFail')));
    }
  }, [t]);

  useEffect(() => {
    if (open) begin();
    return () => {
      const id = loginRef.current;
      loginRef.current = null;
      if (id && !finishedRef.current) cancelCopilotLogin(id).catch(() => undefined);
    };
  }, [open, begin]);

  useEffect(() => {
    if (!open || !start) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try {
        const s = await fetchCopilotLoginStatus(start.login_id);
        if (stopped) return;
        setStatus(s);
        if (s.status === 'ready') {
          finishedRef.current = true;
          onReady({ ...s, login_id: start.login_id });
          return;
        }
        if (s.status === 'failed') return;
      } catch (err) {
        if (stopped) return;
        setError(apiErrorMessage(err, t('llm.copilot.loginFail')));
        return;
      }
      timer = setTimeout(poll, POLL_MS);
    };
    timer = setTimeout(poll, POLL_MS);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [open, start, onReady, t]);

  const copyCode = async () => {
    if (!start) return;
    try {
      await navigator.clipboard.writeText(start.user_code);
      setCopied(true);
    } catch {
      setCopied(false);
    }
  };

  const openGithub = async () => {
    if (!start) return;
    await copyCode();
    window.open(start.verification_uri, '_blank', 'noopener');
  };

  const failed = status?.status === 'failed' ? status.error?.message ?? t('llm.copilot.loginFail') : error;
  const remaining = status?.expires_in ?? start?.expires_in ?? 0;

  let body: ReactNode;
  if (failed) {
    body = (
      <Space direction="vertical" style={{ width: '100%' }}>
        <Alert type="error" showIcon message={failed} />
        <Button icon={<ReloadOutlined />} onClick={begin}>{t('llm.copilot.retry')}</Button>
      </Space>
    );
  } else if (!start) {
    body = <div style={{ textAlign: 'center', padding: 32 }}><Spin /></div>;
  } else if (status?.status === 'loading_models') {
    body = (
      <Space direction="vertical" align="center" style={{ width: '100%', padding: 24 }}>
        <Spin />
        <Text>{t('llm.copilot.loadingModels', { login: status.login })}</Text>
      </Space>
    );
  } else {
    body = (
      <Space direction="vertical" size="middle" style={{ width: '100%' }}>
        <Text>{t('llm.copilot.step1')}</Text>
        <div style={{ textAlign: 'center' }}>
          <Title level={2} copyable={false} style={{ fontFamily: 'Consolas, monospace', letterSpacing: 4, margin: 0 }}>
            {start.user_code}
          </Title>
          <Button size="small" type="text" icon={<CopyOutlined />} onClick={copyCode}>
            {copied ? t('llm.copilot.copied') : t('llm.copilot.copyCode')}
          </Button>
        </div>
        <Button type="primary" block icon={<GithubOutlined />} onClick={openGithub}>
          {t('llm.copilot.openGithub')}
        </Button>
        <Text type="secondary" style={{ fontSize: 12, wordBreak: 'break-all' }}>
          {t('llm.copilot.step2', { url: start.verification_uri })}
        </Text>
        <Space>
          <Spin size="small" />
          <Text type="secondary">
            {t('llm.copilot.waiting', { minutes: Math.max(0, Math.ceil(remaining / 60)) })}
          </Text>
        </Space>
      </Space>
    );
  }

  return (
    <Modal open={open} title={t('llm.copilot.loginTitle')} onCancel={onCancel} footer={null} destroyOnHidden width={440}>
      {body}
    </Modal>
  );
}

/** Model picker options grouped by vendor, with multiplier and policy tags. */
export function copilotModelOptions(models: CopilotModel[], t: TFunction) {
  const groups = new Map<string, CopilotModel[]>();
  for (const m of models) {
    const key = m.vendor || t('llm.copilot.vendorOther');
    groups.set(key, [...(groups.get(key) ?? []), m]);
  }
  return [...groups.entries()].map(([vendor, items]) => ({
    label: `${vendor} (${items.length})`,
    title: vendor,
    options: items.map((m) => {
      const blocked = !!m.policy_state && m.policy_state !== 'enabled';
      return {
        value: m.id,
        search: `${m.id} ${m.name} ${vendor}`.toLowerCase(),
        disabled: blocked || !m.supports_tools,
        label: (
          <Space size={4} wrap>
            <span>{m.name}</span>
            {m.name !== m.id ? <Text type="secondary" style={{ fontSize: 12 }}>{m.id}</Text> : null}
            {m.multiplier != null ? <Tag>{`${m.multiplier}x`}</Tag> : null}
            {blocked ? <Tag color="orange">{t('llm.copilot.policyBlocked')}</Tag> : null}
            {!m.supports_tools ? <Tag color="orange">{t('llm.genaihub.noTools')}</Tag> : null}
          </Space>
        ),
      };
    }),
  }));
}
