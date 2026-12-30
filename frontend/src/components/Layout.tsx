import { useEffect, useState } from 'react';
import { useLocation, useNavigate } from 'react-router-dom';
import { useQuery } from '@tanstack/react-query';
import { Alert, Button, Layout as Shell, Menu, Modal, Select } from 'antd';
import {
  AppstoreOutlined, BulbOutlined, CodeOutlined, DatabaseOutlined,
  GlobalOutlined, RobotOutlined, SearchOutlined, SettingOutlined,
} from '@ant-design/icons';
import { useTranslation } from 'react-i18next';
import { useLanguageStore } from '../i18n/store';
import { fetchConnections } from '../api/connections';

export default function Layout({ children }: { children: React.ReactNode }) {
  const { t, i18n } = useTranslation();
  const { language, setLanguage } = useLanguageStore();
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const [collapsed, setCollapsed] = useState(false);
  const [picker, setPicker] = useState<'search' | 'sql' | null>(null);
  const connections = useQuery({
    queryKey: ['connections'], queryFn: fetchConnections, enabled: !!picker,
  });

  useEffect(() => {
    const shortcut = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        setPicker('search');
      }
    };
    window.addEventListener('keydown', shortcut);
    return () => window.removeEventListener('keydown', shortcut);
  }, []);

  const work = [
    { key: '/', icon: <AppstoreOutlined />, label: t('workspace.home') },
    { key: '/connections', icon: <DatabaseOutlined />, label: t('nav.connections') },
    { key: '/queries', icon: <CodeOutlined />, label: t('workspace.sql') },
    { key: '/nl-query', icon: <RobotOutlined />, label: t('nav.aiQuery') },
  ];
  const management = [
    { key: '/skills', icon: <BulbOutlined />, label: t('nav.skills') },
    { key: '/llm-configs', icon: <SettingOutlined />, label: t('nav.aiConfig') },
  ];
  const pages = [...work, ...management];
  const selected = /^\/(databases|charts)\//.test(pathname)
    ? '/connections' : `/${pathname.split('/')[1]}`;
  const open = (key: string) => {
    if (key === '/queries') {
      setPicker('sql');
      return;
    }
    setPicker(null);
    navigate(key);
  };
  const next = language === 'zh' ? 'en' : 'zh';
  const sqlOnly = picker === 'sql';
  const title = t(sqlOnly ? 'workspace.choose' : 'workspace.search');

  return (
    <Shell style={{ height: '100vh', overflow: 'hidden' }}>
      <Shell.Sider width={208} collapsedWidth={64} collapsible collapsed={collapsed}
        onCollapse={setCollapsed} breakpoint="lg" style={{ overflow: 'auto' }}>
        <div className="rail">
          <div className="brand"><DatabaseOutlined />{!collapsed && t('app.brand')}</div>
          <Menu mode="inline" theme="dark" selectedKeys={[selected]}
            onClick={({ key }) => open(key)}
            items={collapsed ? pages : [
              { type: 'group', label: t('workspace.work'), children: work },
              { type: 'group', label: t('workspace.manage'), children: management },
            ]} />
          <Button type="text" className="language" icon={<GlobalOutlined />}
            title={next === 'zh' ? '中文' : 'English'}
            onClick={() => { setLanguage(next); i18n.changeLanguage(next); }}>
            {!collapsed && (next === 'zh' ? '中文' : 'English')}
          </Button>
        </div>
      </Shell.Sider>
      <Shell>
        <header className="workspace-bar">
          <span>{t(management.some(item => item.key === selected) ? 'workspace.manage' : 'workspace.work')}
            <b>{pages.find(item => item.key === selected)?.label}</b>
          </span>
          <Button type="text" icon={<SearchOutlined />} onClick={() => setPicker('search')}>
            {t('workspace.search')} <kbd>Ctrl K</kbd>
          </Button>
        </header>
        <Shell.Content key={pathname} className={selected === '/' || selected === '/connections' || selected === '/llm-configs'
          ? 'workspace' : 'workspace surface'}>
          {children}
        </Shell.Content>
      </Shell>
      <Modal open={!!picker} destroyOnHidden title={title} onCancel={() => setPicker(null)} footer={null}>
        {connections.isError && <Alert type="error" message={connections.error.message} />}
        {sqlOnly && connections.data?.length === 0
          ? <Button onClick={() => open('/connections')}>{t('connection.add')}</Button>
          : picker && <Select key={picker} autoFocus defaultOpen showSearch optionFilterProp="label"
              placeholder={title} style={{ width: '100%' }} loading={connections.isFetching}
              onSelect={open}
              options={[
                ...(sqlOnly ? [] : pages.map(({ key, label }) => ({ value: key, label }))),
                ...(connections.data ?? []).flatMap(({ name, database }) => [
                  ...(!sqlOnly ? [{ value: `/databases/${name}`, label: `${name} · ${database} · ${t('connection.browse')}` }] : []),
                  { value: `/queries/${name}`, label: `${name} · ${database} · SQL` },
                ]),
              ]} />}
      </Modal>
    </Shell>
  );
}
