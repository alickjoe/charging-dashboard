import { Card, Tag, Button, Space, Popconfirm } from 'antd';
import {
  CheckCircleOutlined,
  CloseCircleOutlined,
  QuestionCircleOutlined,
  ReloadOutlined,
  EyeOutlined,
  EditOutlined,
  DeleteOutlined,
  CodeOutlined,
} from '@ant-design/icons';
import { useNavigate } from 'react-router-dom';
import { useQueryClient } from '@tanstack/react-query';
import { testConnection } from '../api/connections';
import { deleteConnection } from '../api/connections-admin';
import type { ConnectionInfo } from '../types';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useToast } from './Toast';

interface ConnectionCardProps {
  connection: ConnectionInfo;
  onEdit: (conn: ConnectionInfo) => void;
}

export function ConnectionStatus({ connection }: { connection: ConnectionInfo }) {
  const { t } = useTranslation();
  const status = connection.status;
  const icon = status === 'connected' ? <CheckCircleOutlined />
    : status === 'error' ? <CloseCircleOutlined /> : <QuestionCircleOutlined />;
  const colors: Record<string, string> = { connected: 'green', disconnected: 'orange', error: 'red' };
  return (
    <Space wrap size={4}>
      {connection.tunnel_mode && <Tag>{t('connection.tunnelBadge')}</Tag>}
      <Tag icon={icon} color={colors[status]}>{t(`status.${status}`, t('status.unknown'))}</Tag>
    </Space>
  );
}

export function ConnectionActions({ connection, onEdit }: ConnectionCardProps) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [testing, setTesting] = useState(false);
  const { t } = useTranslation();
  const toast = useToast();

  const handleTest = async () => {
    setTesting(true);
    try {
      const result = await testConnection(connection.name);
      if (result.status === 'connected') {
        toast.success(t('msg.testSuccess', { ms: result.latency_ms }));
      } else {
        toast.error(t('msg.testFail'));
      }
      // Update status in cache directly so the card reflects the result
      queryClient.setQueryData<ConnectionInfo[]>(
        ['connections'],
        (old) =>
          (old || []).map((c) =>
            c.name === connection.name
              ? { ...c, status: result.status, last_checked: new Date().toISOString() }
              : c
          )
      );
    } catch {
      toast.error(t('msg.testFail'));
    } finally {
      setTesting(false);
    }
  };

  const handleDelete = async () => {
    try {
      await deleteConnection(connection.name);
      toast.success(t('msg.deleted'));
      queryClient.invalidateQueries({ queryKey: ['connections'] });
    } catch (err: any) {
      toast.error(err?.response?.data?.detail || t('msg.deleteFail'));
    }
  };

  const handleEdit = () => {
    onEdit(connection);
  };

  const handleBrowse = () => {
    navigate(`/databases/${connection.name}`);
  };

  const handleQuery = () => {
    navigate(`/queries/${connection.name}`);
  };

  return (
    <Space size={4} wrap>
      <Button type="link" size="small" icon={<EyeOutlined />} onClick={handleBrowse}
        title={t('connection.browse')} aria-label={t('connection.browse')} />
      <Button type="link" size="small" icon={<CodeOutlined />} onClick={handleQuery}
        title={t('workspace.sql')}>SQL</Button>
      <Button type="text" size="small" icon={<ReloadOutlined />} loading={testing} onClick={handleTest}
        title={t('connection.test')} aria-label={t('connection.test')} />
      <Button type="text" size="small" icon={<EditOutlined />} onClick={handleEdit}
        title={t('common.edit')} aria-label={t('common.edit')} />
      <Popconfirm
        title={t('connection.deleteConfirm')}
        description={t('connection.deleteDesc')}
        onConfirm={handleDelete}
        okText={t('common.delete')}
        cancelText={t('common.cancel')}
        okButtonProps={{ danger: true }}
      >
        <Button danger type="text" size="small" icon={<DeleteOutlined />}
          title={t('common.delete')} aria-label={t('common.delete')} />
      </Popconfirm>
    </Space>
  );
}

export default function ConnectionCard({ connection, onEdit }: ConnectionCardProps) {
  const { t, i18n } = useTranslation();
  return (
    <Card size="small" title={connection.name} extra={<ConnectionStatus connection={connection} />}>
      <Space direction="vertical" style={{ overflowWrap: 'anywhere', width: '100%' }}>
        <div>{t('connection.host')}{connection.host}:{connection.port}</div>
        <div>{t('connection.database')}{connection.database}</div>
        {connection.last_checked && (
          <div>{t('connection.lastChecked')}{new Date(connection.last_checked).toLocaleString(i18n.language)}</div>
        )}
        <ConnectionActions connection={connection} onEdit={onEdit} />
      </Space>
    </Card>
  );
}
