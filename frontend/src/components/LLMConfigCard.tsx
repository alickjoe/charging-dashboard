import { Card, Tag, Button, Space, Popconfirm, Tooltip } from 'antd';
import {
  CheckCircleOutlined,
  EditOutlined,
  DeleteOutlined,
  LoginOutlined,
  LogoutOutlined,
} from '@ant-design/icons';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import {
  testLLMConfig,
  deleteLLMConfig,
  fetchGenaihubStatus,
  genaihubLogin,
  genaihubLogout,
  apiErrorMessage,
} from '../api/llm';
import type { LLMConfig } from '../types';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useToast } from './Toast';

interface LLMConfigCardProps {
  config: LLMConfig;
  onEdit: (config: LLMConfig) => void;
}

function GenaihubStatusRow({ config }: { config: LLMConfig }) {
  const { t } = useTranslation();
  const toast = useToast();
  const queryClient = useQueryClient();
  const [busy, setBusy] = useState<'login' | 'logout' | null>(null);
  const { data: status } = useQuery({
    queryKey: ['genaihub-status', config.id],
    queryFn: () => fetchGenaihubStatus(config.id),
    staleTime: 60_000,
    refetchInterval: 60_000,
  });

  const refresh = () => queryClient.invalidateQueries({ queryKey: ['genaihub-status'] });

  const handleLogin = async () => {
    setBusy('login');
    try {
      const res = await genaihubLogin({
        env: config.genaihub_env!,
        auth_mode: config.auth_mode!,
        config_id: config.id,
      });
      toast.success(t('llm.genaihub.loginOk', { account: res.account, count: res.models.length }), 5);
    } catch (err: any) {
      toast.error(apiErrorMessage(err, t('llm.genaihub.loginFail')), 8);
    } finally {
      setBusy(null);
      refresh();
    }
  };

  const handleLogout = async () => {
    setBusy('logout');
    try {
      await genaihubLogout(config.id);
      toast.success(t('llm.genaihub.loggedOut'));
    } catch (err: any) {
      toast.error(apiErrorMessage(err, t('msg.operationFail')));
    } finally {
      setBusy(null);
      refresh();
    }
  };

  let badge;
  if (status?.last_error_code && status.last_error_code !== 'LOGIN_REQUIRED') {
    badge = (
      <Tooltip title={status.last_error_message}>
        <Tag color="red">{t('llm.genaihub.statusError', { code: status.last_error_code })}</Tag>
      </Tooltip>
    );
  } else if (status?.logged_in) {
    const minutes = status.expires_at ? Math.max(0, Math.round((status.expires_at * 1000 - Date.now()) / 60000)) : null;
    badge = (
      <Tag color="green">
        {minutes !== null ? t('llm.genaihub.statusLoggedIn', { minutes }) : t('llm.genaihub.statusRefreshable')}
      </Tag>
    );
  } else {
    badge = <Tag>{t('llm.genaihub.statusLoggedOut')}</Tag>;
  }

  return (
    <>
      <div>
        <strong>{t('llm.genaihub.loginStatus')}: </strong>
        {badge}
      </div>
      <Space wrap>
        <Button size="small" icon={<LoginOutlined />} loading={busy === 'login'} onClick={handleLogin}>
          {busy === 'login' ? t('llm.genaihub.loggingIn') : t('llm.genaihub.relogin')}
        </Button>
        <Button size="small" icon={<LogoutOutlined />} loading={busy === 'logout'} onClick={handleLogout} disabled={!status?.logged_in}>
          {t('llm.genaihub.logout')}
        </Button>
      </Space>
    </>
  );
}

export default function LLMConfigCard({ config, onEdit }: LLMConfigCardProps) {
  const queryClient = useQueryClient();
  const [testing, setTesting] = useState(false);
  const { t } = useTranslation();
  const toast = useToast();
  const isGenaihub = config.provider === 'genaihub';

  const handleTest = async () => {
    setTesting(true);
    try {
      const result = await testLLMConfig(config.id);
      if (result.status === 'ok') {
        toast.success(
          isGenaihub
            ? `${t('msg.testSuccess', { ms: result.latency_ms })} — ${result.message}`
            : t('msg.testSuccess', { ms: result.latency_ms }),
          isGenaihub ? 8 : 5,
        );
      } else {
        toast.error(isGenaihub ? `${t('msg.testFail')}: ${result.message}` : t('msg.testFail'), isGenaihub ? 10 : 5);
      }
    } catch (err: any) {
      toast.error(apiErrorMessage(err, t('msg.testFail')), 5);
    } finally {
      setTesting(false);
      if (isGenaihub) queryClient.invalidateQueries({ queryKey: ['genaihub-status', config.id] });
    }
  };

  const handleDelete = async () => {
    try {
      await deleteLLMConfig(config.id);
      toast.success(t('msg.deleted'));
      queryClient.invalidateQueries({ queryKey: ['llm-configs'] });
    } catch (err: any) {
      toast.error(err?.response?.data?.detail || t('msg.deleteFail'));
    }
  };

  return (
    <Card
      title={config.name}
      extra={
        <Space size={4}>
          {isGenaihub ? <Tag color="geekblue">GenAI Hub</Tag> : null}
          {config.is_default ? <Tag color="blue">{t('llm.default')}</Tag> : null}
        </Space>
      }
      style={{ width: '100%' }}
    >
      <Space direction="vertical" style={{ width: '100%' }}>
        {isGenaihub ? (
          <div>
            <strong>{t('llm.genaihub.env')}: </strong>
            <span style={{ wordBreak: 'break-all' }}>
              {(config.genaihub_env ?? '').toUpperCase()} · {config.aad_username} ·{' '}
              {config.auth_mode === 'ropc' ? t('llm.genaihub.authModeRopcShort') : t('llm.genaihub.authModeBrowserShort')}
            </span>
          </div>
        ) : (
          <>
            <div>
              <strong>{t('llm.apiBase')}: </strong>
              <span style={{ wordBreak: 'break-all' }}>{config.api_base}</span>
            </div>
            <div>
              <strong>{t('llm.apiKey')}: </strong>
              <code>{config.api_key_masked}</code>
            </div>
          </>
        )}
        <div>
          <strong>{t('llm.model')}: </strong>
          {config.model}
        </div>
        {isGenaihub ? <GenaihubStatusRow config={config} /> : null}
        <Space wrap style={{ marginTop: 8 }}>
          <Button
            icon={<EditOutlined />}
            onClick={() => onEdit(config)}
          >
            {t('common.edit')}
          </Button>
          <Button
            icon={<CheckCircleOutlined />}
            onClick={handleTest}
            loading={testing}
          >
            {t('llm.test')}
          </Button>
          <Popconfirm
            title={t('llm.deleteConfirm')}
            onConfirm={handleDelete}
            okText={t('common.delete')}
            cancelText={t('common.cancel')}
            okButtonProps={{ danger: true }}
          >
            <Button danger icon={<DeleteOutlined />}>
              {t('common.delete')}
            </Button>
          </Popconfirm>
        </Space>
      </Space>
    </Card>
  );
}
