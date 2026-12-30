import { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Spin, Alert, Button, Input, Segmented, Select, Table, Empty } from 'antd';
import { ArrowRightOutlined, PlusOutlined, RobotOutlined, SearchOutlined } from '@ant-design/icons';
import { Link } from 'react-router-dom';
import { fetchConnections } from '../api/connections';
import ConnectionCard, { ConnectionActions, ConnectionStatus } from '../components/ConnectionCard';
import ConnectionFormModal from './ConnectionFormModal';
import type { ConnectionInfo } from '../types';
import { useTranslation } from 'react-i18next';

export default function ConnectionListPage({ overview = false }: { overview?: boolean }) {
  const { t, i18n } = useTranslation();
  const [search, setSearch] = useState('');
  const [status, setStatus] = useState('all');
  const [view, setView] = useState(window.innerWidth < 768 ? 'cards' : 'list');
  const [modalOpen, setModalOpen] = useState(false);
  const [editingConnection, setEditingConnection] = useState<ConnectionInfo | null>(null);

  const {
    data: connections,
    isLoading,
    isError,
    error,
  } = useQuery({
    queryKey: ['connections'],
    queryFn: fetchConnections,
    refetchInterval: 30000,
  });

  const handleAdd = () => {
    setEditingConnection(null);
    setModalOpen(true);
  };

  const handleEdit = (conn: ConnectionInfo) => {
    setEditingConnection(conn);
    setModalOpen(true);
  };

  const handleCloseModal = () => {
    setModalOpen(false);
    setEditingConnection(null);
  };

  if (isLoading) {
    return (
      <div style={{ textAlign: 'center', padding: 80 }}>
        <Spin size="large" />
      </div>
    );
  }

  if (isError) {
    return (
      <Alert
        type="error"
        message={t('common.loadError')}
        description={(error as Error)?.message || t('connection.loadErrorDesc')}
        showIcon
      />
    );
  }

  const items = connections ?? [];
  const connected = items.filter(c => c.status === 'connected').length;
  const filtered = items.filter(c =>
    (status === 'all' || c.status === status) &&
    [c.label, c.name, c.host, c.database].some(s => s.toLowerCase().includes(search.trim().toLowerCase()))
  );

  return (
    <div style={{ flex: 1, minHeight: 0, overflowY: 'auto', overflowX: 'hidden' }}>
      <div className="page-heading">
        <h2>{t(overview ? 'workspace.home' : 'connection.title')}</h2>
        <Button type="primary" icon={<PlusOutlined />} onClick={handleAdd}>
          {t('connection.add')}
        </Button>
      </div>

      {overview && <>
        <div className="metrics">
          <div>{t('workspace.total')}<strong>{items.length}</strong></div>
          <div>{t('status.connected')}<strong>{connected}</strong></div>
          <div>{t('workspace.check')}<strong>{items.length - connected}</strong></div>
        </div>
        <Link className="assistant-link" to="/nl-query">
          <RobotOutlined />
          <div><strong>{t('workspace.assistant')}</strong><br />{t('workspace.intro')}</div>
          <b>{t('workspace.ask')} <ArrowRightOutlined /></b>
        </Link>
      </>}
      {items.length === 0 ? (
        <Alert
          type="info"
          message={t('connection.empty')}
          description={t('connection.emptyDesc')}
          showIcon
        />
      ) : (
        <div className="sources">
          <div className="source-tools">
            {overview && <strong>{t('nav.connections')}</strong>}
            <Input allowClear prefix={<SearchOutlined />} placeholder={t('workspace.filter')}
              value={search} onChange={e => setSearch(e.target.value)} />
            <Select value={status} onChange={setStatus} style={{ minWidth: 130 }}
              options={['all', 'connected', 'disconnected', 'error', 'unknown'].map(value => ({
                value, label: t(value === 'all' ? 'workspace.all' : `status.${value}`),
              }))} />
            <Segmented value={view} onChange={setView}
              options={['list', 'cards'].map(value => ({ value, label: t(`workspace.${value}`) }))} />
          </div>
          {!filtered.length ? <Empty image={Empty.PRESENTED_IMAGE_SIMPLE} /> : view === 'cards' ? (
            <div className="connection-grid">
              {filtered.map(conn => <ConnectionCard key={conn.name} connection={conn} onEdit={handleEdit} />)}
            </div>
          ) : (
            <Table<ConnectionInfo> size="middle" rowKey="name" dataSource={filtered} pagination={false}
              scroll={{ x: 830 }} columns={[
                { title: t('connectionForm.name'), render: (_, c) => <><strong>{c.name}</strong><div className="endpoint">{c.host}:{c.port}</div></> },
                { title: t('connectionForm.database'), dataIndex: 'database' },
                { title: t('workspace.status'), render: (_, c) => <ConnectionStatus connection={c} /> },
                { title: t('connection.lastChecked'), render: (_, c) => c.last_checked ? new Date(c.last_checked).toLocaleString(i18n.language) : '—' },
                { title: t('workspace.actions'), width: 230, render: (_, c) => <ConnectionActions connection={c} onEdit={handleEdit} /> },
              ]} />
          )}
        </div>
      )}

      <ConnectionFormModal
        open={modalOpen}
        editingConnection={editingConnection}
        onClose={handleCloseModal}
      />
    </div>
  );
}
