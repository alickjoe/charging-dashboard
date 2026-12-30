import React, { useMemo } from 'react';
import ReactDOM from 'react-dom/client';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { BrowserRouter, HashRouter } from 'react-router-dom';
import { ConfigProvider, App as AntdApp } from 'antd';
import enUS from 'antd/locale/en_US';
import zhCN from 'antd/locale/zh_CN';
import App from './App';
import './i18n';
import { useLanguageStore } from './i18n/store';
import { ToastProvider } from './components/Toast';
import './workspace.css';

// Prevent body-level scrolling
document.body.style.margin = '0';
document.body.style.overflow = 'hidden';

const isElectron = typeof window !== 'undefined' && window.__ELECTRON__ === true;

function RouterWrapper({ children }: { children: React.ReactNode }) {
  return isElectron ? (
    <HashRouter>{children}</HashRouter>
  ) : (
    <BrowserRouter>{children}</BrowserRouter>
  );
}

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      refetchOnWindowFocus: false,
      retry: 1,
    },
  },
});

function LocaleWrapper({ children }: { children: React.ReactNode }) {
  const language = useLanguageStore((s) => s.language);
  const antdLocale = useMemo(() => (language === 'zh' ? zhCN : enUS), [language]);
  return (
    <ConfigProvider locale={antdLocale} theme={{
      token: {
        colorPrimary: '#087b70', colorInfo: '#087b70', colorText: '#203337',
        colorTextSecondary: '#52686b', colorBgLayout: '#f3f5f5',
        colorBorderSecondary: '#dfe7e6', borderRadius: 6,
        fontFamily: '"Segoe UI", "Microsoft YaHei", sans-serif',
      },
      components: {
        Layout: { siderBg: '#16282c', triggerBg: '#16282c', triggerColor: '#79dfc8' },
        Menu: {
          darkItemBg: '#16282c', darkItemColor: '#b8cbcc',
          darkItemSelectedBg: '#24474a', darkItemSelectedColor: '#79dfc8',
          darkItemHoverBg: '#203c40', darkGroupTitleColor: '#93acad',
        },
        Table: { headerBg: '#f6f9f8', rowHoverBg: '#eff8f6' },
        Button: { primaryShadow: 'none' },
      },
    }}>
      <AntdApp>{children}</AntdApp>
    </ConfigProvider>
  );
}

ReactDOM.createRoot(document.getElementById('root')!).render(
  <ToastProvider>
    <QueryClientProvider client={queryClient}>
      <RouterWrapper>
        <LocaleWrapper>
          <App />
        </LocaleWrapper>
      </RouterWrapper>
    </QueryClientProvider>
  </ToastProvider>
);
