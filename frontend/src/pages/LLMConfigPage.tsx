import { useCallback, useEffect, useState } from 'react';
import type { ReactNode } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Row, Col, Modal, Form, Input, InputNumber, Switch, Button, Spin, Alert, Card, Space, Typography, Radio, Select, Tag, Checkbox } from 'antd';
import { PlusOutlined, LoginOutlined, GithubOutlined } from '@ant-design/icons';
import {
  fetchLLMConfigs, createLLMConfig, updateLLMConfig, fetchAIQuerySettings, updateAIQuerySettings,
  fetchGenaihubEnvironments, fetchGenaihubModels, genaihubLogin, apiErrorMessage,
  fetchCopilotInfo, fetchCopilotModels,
} from '../api/llm';
import type { AIQuerySettingsUpdate, AIQuerySettingsValues } from '../api/llm';
import LLMConfigCard from '../components/LLMConfigCard';
import { CopilotLoginModal, copilotModelOptions } from '../components/CopilotLogin';
import type { CopilotLoginResult } from '../components/CopilotLogin';
import type { CopilotModel, GenaihubModel, GenaihubTier, LLMConfig, LLMConfigFormData } from '../types';

// Mirrors backend-rs services/genaihub/rate_limiter.rs TIERS.
const GENAIHUB_TIERS: { value: GenaihubTier; rpm: number; tpm: number }[] = [
  { value: 'DEFAULT', rpm: 100, tpm: 25_000 },
  { value: 'TIER_1', rpm: 200, tpm: 50_000 },
  { value: 'TIER_2', rpm: 300, tpm: 100_000 },
  { value: 'TIER_3', rpm: 500, tpm: 200_000 },
  { value: 'TIER_4', rpm: 500, tpm: 200_000 },
  { value: 'TIER_5', rpm: 500, tpm: 200_000 },
];
import { useTranslation } from 'react-i18next';
import { useToast } from '../components/Toast';

const { Text } = Typography;

// Small labelled wrapper for the global AI query settings fields.
function SettingField({ label, hint, children }: { label: string; hint?: string; children: ReactNode }) {
  return (
    <div>
      <div style={{ marginBottom: 4 }}>
        <Text type="secondary" style={{ fontSize: 12 }}>{label}</Text>
      </div>
      {children}
      {hint ? (
        <div style={{ marginTop: 2 }}>
          <Text type="secondary" style={{ fontSize: 11 }}>{hint}</Text>
        </div>
      ) : null}
    </div>
  );
}

export default function LLMConfigPage() {
  const { t } = useTranslation();
  const toast = useToast();
  const queryClient = useQueryClient();
  const [modalOpen, setModalOpen] = useState(false);
  const [editingConfig, setEditingConfig] = useState<LLMConfig | null>(null);
  const [form] = Form.useForm<LLMConfigFormData>();
  const [saving, setSaving] = useState(false);
  const [loggingIn, setLoggingIn] = useState(false);
  const [gaihModels, setGaihModels] = useState<GenaihubModel[]>([]);
  const [modelSearch, setModelSearch] = useState('');
  const watchedProvider = Form.useWatch('provider', form);
  const watchedAuthMode = Form.useWatch('auth_mode', form);
  const watchedEnv = Form.useWatch('genaihub_env', form);
  const watchedModel = Form.useWatch('model', form);
  const isGenaihub = watchedProvider === 'genaihub';
  const isCopilot = watchedProvider === 'github_copilot';
  const [copilotLogin, setCopilotLogin] = useState<CopilotLoginResult | null>(null);
  const [copilotModels, setCopilotModels] = useState<CopilotModel[]>([]);
  const [copilotModelsError, setCopilotModelsError] = useState<string | null>(null);
  const [copilotModalOpen, setCopilotModalOpen] = useState(false);

  const { data: copilotInfo } = useQuery({
    queryKey: ['copilot-info'],
    queryFn: fetchCopilotInfo,
    staleTime: Infinity,
  });

  const { data: gaihEnvs } = useQuery({
    queryKey: ['genaihub-environments'],
    queryFn: fetchGenaihubEnvironments,
    staleTime: Infinity,
  });

  const { data: configs, isLoading, isError } = useQuery({
    queryKey: ['llm-configs'],
    queryFn: fetchLLMConfigs,
  });

  // Global AI query settings (apply to every model / every AI query)
  const { data: aiSettings, isError: generalIsError } = useQuery({
    queryKey: ['ai-query-settings'],
    queryFn: fetchAIQuerySettings,
  });
  const [general, setGeneral] = useState<AIQuerySettingsValues | null>(null);

  useEffect(() => {
    if (aiSettings) setGeneral(aiSettings.values);
  }, [aiSettings]);

  const saveGeneralMutation = useMutation({
    mutationFn: (payload: AIQuerySettingsUpdate) => updateAIQuerySettings(payload),
    onSuccess: (data) => {
      queryClient.invalidateQueries({ queryKey: ['ai-query-settings'] });
      setGeneral(data.values);
      toast.success(t('llm.generalSettings.saved'));
    },
    onError: () => toast.error(t('llm.generalSettings.saveError')),
  });

  const setGeneralValue = (patch: Partial<AIQuerySettingsValues>) => {
    setGeneral((prev) => (prev ? { ...prev, ...patch } : prev));
  };

  // Empty InputNumber -> fall back to the server default (never send null for these fields).
  const numberChange = (key: keyof AIQuerySettingsValues) => (value: number | null) => {
    const fallback = aiSettings?.defaults[key] ?? 0;
    setGeneralValue({ [key]: value ?? fallback } as Partial<AIQuerySettingsValues>);
  };

  const handleSaveGeneral = () => {
    if (general) saveGeneralMutation.mutate(general);
  };

  const handleResetGeneral = () => {
    if (aiSettings) setGeneral(aiSettings.defaults);
  };

  const resetCopilot = () => {
    setCopilotLogin(null);
    setCopilotModels([]);
    setCopilotModelsError(null);
  };

  const handleAdd = () => {
    setEditingConfig(null);
    setGaihModels([]);
    resetCopilot();
    form.resetFields();
    form.setFieldsValue({
      temperature: 0.1, max_tokens: 4096, is_default: false, model: 'gpt-4o',
      provider: 'openai_compatible', genaihub_env: 'qa', auth_mode: 'device_browser',
      genaihub_tier: 'DEFAULT',
    });
    setModalOpen(true);
  };

  const handleEdit = (cfg: LLMConfig) => {
    setEditingConfig(cfg);
    setGaihModels([]);
    resetCopilot();
    form.resetFields();
    form.setFieldsValue({
      name: cfg.name,
      api_base: cfg.provider === 'openai_compatible' ? cfg.api_base : '',
      api_key: '',
      model: cfg.model,
      temperature: cfg.temperature,
      max_tokens: cfg.max_tokens,
      is_default: cfg.is_default,
      provider: cfg.provider ?? 'openai_compatible',
      genaihub_env: cfg.genaihub_env || 'qa',
      auth_mode: cfg.auth_mode || 'device_browser',
      aad_username: cfg.aad_username ?? '',
      aad_password: '',
      aad_totp_secret: '',
      clear_totp_secret: false,
      genaihub_tier: cfg.genaihub_tier || 'DEFAULT',
    });
    setModalOpen(true);
    if (cfg.provider === 'genaihub') {
      // Uses the existing login only — never starts a browser.
      fetchGenaihubModels(cfg.id).then(setGaihModels).catch(() => undefined);
    }
    if (cfg.provider === 'github_copilot' && cfg.github_login) {
      fetchCopilotModels(cfg.id)
        .then(setCopilotModels)
        .catch((err) => setCopilotModelsError(apiErrorMessage(err, t('llm.copilot.modelsFail'))));
    }
  };

  const handleCopilotReady = useCallback((res: CopilotLoginResult) => {
    setCopilotModalOpen(false);
    setCopilotLogin(res);
    setCopilotModels(res.models);
    setCopilotModelsError(res.models_error);
    if (res.models_error) {
      toast.error(res.models_error, 10);
    } else {
      toast.success(t('llm.copilot.loginOk', { login: res.login, count: res.models.length }), 5);
    }
    const usable = res.models.filter((m) => m.supports_tools && (!m.policy_state || m.policy_state === 'enabled'));
    if (usable.length && !usable.some((m) => m.id === form.getFieldValue('model'))) {
      form.setFieldsValue({ model: usable[0].id });
    }
    if (!form.getFieldValue('name')) {
      form.setFieldsValue({ name: `GitHub Copilot (${res.login})` });
    }
  }, [form, t, toast]);

  const handleGenaihubLogin = async () => {
    try {
      const values = await form.validateFields(['genaihub_env', 'auth_mode', 'aad_username']);
      const extra = form.getFieldsValue(['aad_password', 'aad_totp_secret']);
      setLoggingIn(true);
      const res = await genaihubLogin({
        env: values.genaihub_env!,
        auth_mode: values.auth_mode!,
        username: values.aad_username,
        password: extra.aad_password || undefined,
        totp_secret: extra.aad_totp_secret || undefined,
        config_id: editingConfig?.provider === 'genaihub' ? editingConfig.id : undefined,
      });
      setGaihModels(res.models);
      toast.success(t('llm.genaihub.loginOk', { account: res.account, count: res.models.length }), 5);
      if (res.models_error) toast.error(res.models_error, 6);
      const current = form.getFieldValue('model');
      if ((!current || !current.startsWith('gaih-')) && res.models.some((m) => m.name === 'gaih-gpt-5-1')) {
        form.setFieldsValue({ model: 'gaih-gpt-5-1' });
      }
      if (editingConfig) queryClient.invalidateQueries({ queryKey: ['genaihub-status', editingConfig.id] });
    } catch (err: any) {
      if (err?.errorFields) return;
      toast.error(apiErrorMessage(err, t('llm.genaihub.loginFail')), 8);
    } finally {
      setLoggingIn(false);
    }
  };

  const handleSubmit = async () => {
    try {
      const values = await form.validateFields();
      setSaving(true);
      const payload: Partial<LLMConfigFormData> = { ...values };
      const genaihubKeys = ['genaihub_env', 'auth_mode', 'aad_username', 'aad_password', 'aad_totp_secret', 'clear_totp_secret', 'genaihub_tier'] as const;
      if (payload.provider === 'genaihub') {
        delete payload.api_base;
        delete payload.api_key;
        if (!payload.aad_password) delete payload.aad_password;
        if (!payload.aad_totp_secret) delete payload.aad_totp_secret;
      } else if (payload.provider === 'github_copilot') {
        delete payload.api_base;
        delete payload.api_key;
        for (const k of genaihubKeys) delete payload[k];
        if (copilotLogin) {
          payload.copilot_login_id = copilotLogin.login_id;
        } else if (!(editingConfig?.provider === 'github_copilot' && editingConfig.github_login)) {
          toast.error(t('llm.copilot.loginFirst'));
          return;
        }
      } else {
        for (const k of genaihubKeys) {
          delete payload[k];
        }
        if (editingConfig && !payload.api_key) delete payload.api_key;
      }
      if (!payload.clear_totp_secret) delete payload.clear_totp_secret;
      if (editingConfig) {
        await updateLLMConfig(editingConfig.id, payload);
        toast.success(t('msg.updated'));
      } else {
        await createLLMConfig(payload as LLMConfigFormData);
        toast.success(t('msg.created'));
      }
      queryClient.invalidateQueries({ queryKey: ['llm-configs'] });
      queryClient.invalidateQueries({ queryKey: ['genaihub-status'] });
      setModalOpen(false);
    } catch (err: any) {
      if (err?.errorFields) return;
      toast.error(apiErrorMessage(err, t('msg.operationFail')));
    } finally {
      setSaving(false);
    }
  };

  const toModelOption = (m: GenaihubModel) => ({
    value: m.name,
    label: (
      <Space size={4}>
        <span>{m.name}</span>
        {m.onprem ? <Tag color="purple">{t('llm.genaihub.onprem')}</Tag> : null}
        {!m.supports_tools ? <Tag color="orange">{t('llm.genaihub.noTools')}</Tag> : null}
      </Space>
    ),
  });
  // antd Select has no free-text input, so typed / saved names outside the catalog get a "Custom" group.
  const catalogNames = new Set(gaihModels.map((m) => m.name));
  const customValues: string[] = [];
  const typed = modelSearch.trim();
  if (typed && !catalogNames.has(typed)) customValues.push(typed);
  if (watchedModel && !catalogNames.has(watchedModel) && watchedModel !== typed) customValues.push(watchedModel);
  // Custom group goes last so Enter picks a catalog match first; it is the only option when nothing matches.
  const modelOptions = [
    { title: t('llm.genaihub.groupCloud'), options: gaihModels.filter((m) => !m.onprem && m.supports_tools).map(toModelOption) },
    { title: t('llm.genaihub.groupCloudNoTools'), options: gaihModels.filter((m) => !m.onprem && !m.supports_tools).map(toModelOption) },
    { title: t('llm.genaihub.groupOnprem'), options: gaihModels.filter((m) => m.onprem).map(toModelOption) },
  ]
    .filter((g) => g.options.length)
    .map((g) => ({ label: `${g.title} (${g.options.length})`, title: g.title, options: g.options }) as {
      label: string; title: string; options: { value: string; label: ReactNode }[];
    });
  if (customValues.length) {
    modelOptions.push({
      label: t('llm.genaihub.groupCustom'),
      title: t('llm.genaihub.groupCustom'),
      options: customValues.map((v) => ({
        value: v,
        label: v === typed ? t('llm.genaihub.useCustomModel', { name: v }) : v,
      })),
    });
  }
  const selectedNoTools = gaihModels.find((m) => m.name === watchedModel)?.supports_tools === false;
  const envBaseUrl = gaihEnvs?.find((e) => e.key === watchedEnv)?.base_url;

  return (
    <div style={{ flex: 1, minHeight: 0, overflowY: 'auto', overflowX: 'hidden' }}>
      <div className="page-heading">
        <h2>{t('llm.title')}</h2>
        <Button type="primary" icon={<PlusOutlined />} onClick={handleAdd}>{t('llm.add')}</Button>
      </div>

      {/* AI query settings shared by all models — see docs/specs/ai-query-limits-and-process-collapse.md */}
      <Card size="small" style={{ marginBottom: 24 }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', gap: 12, flexWrap: 'wrap', marginBottom: 12 }}>
          <div>
            <Text strong>{t('llm.generalSettings.title')}</Text>
            <div><Text type="secondary" style={{ fontSize: 12 }}>{t('llm.generalSettings.desc')}</Text></div>
          </div>
          <Space>
            <Button size="small" onClick={handleResetGeneral} disabled={!aiSettings}>
              {t('llm.generalSettings.reset')}
            </Button>
            <Button
              size="small"
              type="primary"
              onClick={handleSaveGeneral}
              loading={saveGeneralMutation.isPending}
              disabled={!general}
            >
              {t('llm.generalSettings.save')}
            </Button>
          </Space>
        </div>
        {generalIsError ? (
          <Alert type="error" message={t('llm.generalSettings.loadError')} showIcon />
        ) : !general ? (
          <div style={{ textAlign: 'center', padding: 24 }}><Spin /></div>
        ) : (
          <Row gutter={[16, 12]}>
            <Col xs={24} sm={12} lg={8}>
              <SettingField label={t('llm.generalSettings.maxRounds')}>
                <InputNumber
                  min={1}
                  max={2000}
                  style={{ width: '100%' }}
                  value={general.max_rounds}
                  onChange={numberChange('max_rounds')}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField
                label={t('llm.generalSettings.maxToolCalls')}
                hint={t('llm.generalSettings.maxToolCallsHint')}
              >
                <InputNumber
                  min={10}
                  max={3000}
                  style={{ width: '100%' }}
                  value={general.max_tool_calls}
                  onChange={numberChange('max_tool_calls')}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField
                label={t('llm.generalSettings.maxQuerySeconds')}
                hint={t('llm.generalSettings.maxQuerySecondsHint')}
              >
                <InputNumber
                  min={60}
                  max={7200}
                  style={{ width: '100%' }}
                  value={general.max_query_seconds}
                  onChange={numberChange('max_query_seconds')}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField label={t('llm.generalSettings.maxTokens')}>
                <InputNumber
                  min={1}
                  max={32768}
                  style={{ width: '100%' }}
                  placeholder={t('llm.generalSettings.maxTokensPlaceholder')}
                  value={general.max_tokens}
                  onChange={(value) => setGeneralValue({ max_tokens: value })}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField label={t('llm.generalSettings.requestTimeout')}>
                <InputNumber
                  min={10}
                  max={1800}
                  style={{ width: '100%' }}
                  value={general.request_timeout_sec}
                  onChange={numberChange('request_timeout_sec')}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField label={t('llm.generalSettings.maxResultRows')}>
                <InputNumber
                  min={10}
                  max={1000}
                  style={{ width: '100%' }}
                  value={general.max_result_rows}
                  onChange={numberChange('max_result_rows')}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField label={t('llm.generalSettings.autoContinue')} hint={t('llm.generalSettings.autoContinueHint')}>
                <InputNumber
                  min={0}
                  max={5}
                  style={{ width: '100%' }}
                  value={general.auto_continue_rounds}
                  onChange={numberChange('auto_continue_rounds')}
                />
              </SettingField>
            </Col>
            <Col xs={24} sm={12} lg={8}>
              <SettingField label={t('llm.generalSettings.maxHistory')} hint={t('llm.generalSettings.maxHistoryHint')}>
                <InputNumber
                  min={0}
                  max={200}
                  style={{ width: '100%' }}
                  value={general.max_history_messages}
                  onChange={numberChange('max_history_messages')}
                />
              </SettingField>
            </Col>
          </Row>
        )}
      </Card>

      {isLoading ? (
        <div style={{ textAlign: 'center', padding: 80 }}><Spin size="large" /></div>
      ) : isError ? (
        <Alert type="error" message={t('common.loadError')} showIcon />
      ) : (!configs || configs.length === 0) ? (
        <Alert
          type="info"
          message={t('llm.empty')}
          showIcon
        />
      ) : (
        <Row gutter={[16, 16]}>
          {configs.map((cfg) => (
            <Col xs={24} sm={24} md={12} lg={8} key={cfg.id}>
              <LLMConfigCard config={cfg} onEdit={handleEdit} />
            </Col>
          ))}
        </Row>
      )}

      <Modal
        title={editingConfig ? t('llm.editTitle') : t('llm.createTitle')}
        open={modalOpen}
        onCancel={() => setModalOpen(false)}
        onOk={handleSubmit}
        confirmLoading={saving}
        width={560}
      >
        <Form form={form} layout="vertical">
          <Form.Item name="provider" label={t('llm.genaihub.provider')}>
            <Radio.Group
              optionType="button"
              options={[
                { value: 'openai_compatible', label: t('llm.genaihub.providerOpenai') },
                { value: 'genaihub', label: t('llm.genaihub.providerGenaihub') },
                ...(copilotInfo?.available || editingConfig?.provider === 'github_copilot'
                  ? [{ value: 'github_copilot', label: t('llm.copilot.provider') }]
                  : []),
              ]}
              onChange={() => setGaihModels([])}
            />
          </Form.Item>
          <Form.Item name="name" label={t('llm.name')} rules={[{ required: true, message: t('validation.nameRequired') }]}>
            <Input placeholder={t('llm.namePlaceholder')} />
          </Form.Item>
          {isCopilot ? (
            <>
              <Form.Item label={t('llm.copilot.account')} extra={t('llm.copilot.accountHint')}>
                <Space wrap>
                  {copilotLogin?.login || (editingConfig?.provider === 'github_copilot' && editingConfig.github_login) ? (
                    <Tag icon={<GithubOutlined />} color="green">
                      {copilotLogin?.login || editingConfig?.github_login}
                    </Tag>
                  ) : (
                    <Tag>{t('llm.copilot.notSignedIn')}</Tag>
                  )}
                  <Button icon={<GithubOutlined />} onClick={() => setCopilotModalOpen(true)}>
                    {copilotLogin || editingConfig?.github_login ? t('llm.copilot.switchAccount') : t('llm.copilot.signIn')}
                  </Button>
                </Space>
              </Form.Item>
              {copilotModelsError ? (
                <Alert type="warning" showIcon style={{ marginBottom: 16 }} message={copilotModelsError} />
              ) : null}
              <Form.Item
                name="model"
                label={t('llm.model')}
                extra={copilotModels.length ? t('llm.copilot.modelCount', { count: copilotModels.length }) : t('llm.copilot.modelHint')}
                rules={[{ required: true, message: t('llm.copilot.modelRequired') }]}
              >
                <Select
                  showSearch
                  options={copilotModelOptions(copilotModels, t)}
                  placeholder={t('llm.copilot.modelHint')}
                  filterOption={(input, option) => {
                    const search = option && 'search' in option ? String(option.search ?? '') : '';
                    return search.includes(input.trim().toLowerCase());
                  }}
                  notFoundContent={t('llm.copilot.modelHint')}
                  popupMatchSelectWidth
                />
              </Form.Item>
            </>
          ) : !isGenaihub ? (
            <>
              <Form.Item name="api_base" label={t('llm.apiBase')} rules={[{ required: true, message: t('validation.apiBaseRequired') }]}>
                <Input placeholder={t('llm.apiBasePlaceholder')} />
              </Form.Item>
              <Form.Item
                name="api_key"
                label={t('llm.apiKey')}
                rules={[{ required: !editingConfig || editingConfig.provider === 'genaihub', message: t('validation.apiKeyRequired') }]}
              >
                <Input.Password placeholder={editingConfig && editingConfig.provider !== 'genaihub' ? t('connectionForm.passwordEditPlaceholder') : t('llm.apiKeyPlaceholder')} />
              </Form.Item>
              <Form.Item name="model" label={t('llm.model')} rules={[{ required: true }]}>
                <Input placeholder={t('llm.modelPlaceholder')} />
              </Form.Item>
            </>
          ) : (
            <>
              <Form.Item name="genaihub_env" label={t('llm.genaihub.env')} extra={envBaseUrl} rules={[{ required: true }]}>
                <Radio.Group
                  options={(gaihEnvs ?? [{ key: 'qa', label: 'QA' }, { key: 'prd', label: 'PROD' }]).map((e) => ({ value: e.key, label: e.label }))}
                  onChange={() => setGaihModels([])}
                />
              </Form.Item>
              <Form.Item
                name="auth_mode"
                label={t('llm.genaihub.authMode')}
                extra={watchedAuthMode === 'device_browser' ? t('llm.genaihub.authModeBrowserHint') : t('llm.genaihub.authModeRopcHint')}
              >
                <Radio.Group
                  options={[
                    { value: 'device_browser', label: t('llm.genaihub.authModeBrowser') },
                    { value: 'ropc', label: t('llm.genaihub.authModeRopc') },
                  ]}
                />
              </Form.Item>
              <Form.Item name="aad_username" label={t('llm.genaihub.username')} rules={[{ required: true, message: t('llm.genaihub.usernameRequired') }]}>
                <Input placeholder="name@volvo.com" autoComplete="off" />
              </Form.Item>
              <Form.Item
                name="aad_password"
                label={t('llm.genaihub.password')}
                rules={[{ required: !editingConfig || editingConfig.provider !== 'genaihub', message: t('llm.genaihub.passwordRequired') }]}
              >
                <Input.Password
                  autoComplete="new-password"
                  placeholder={editingConfig?.provider === 'genaihub' ? t('connectionForm.passwordEditPlaceholder') : ''}
                />
              </Form.Item>
              {watchedAuthMode === 'device_browser' ? (
                <>
                  <Form.Item name="aad_totp_secret" label={t('llm.genaihub.totp')} extra={t('llm.genaihub.totpHint')}>
                    <Input.Password
                      autoComplete="off"
                      placeholder={editingConfig?.has_totp_secret ? t('connectionForm.passwordEditPlaceholder') : t('llm.genaihub.totpPlaceholder')}
                    />
                  </Form.Item>
                  {editingConfig?.has_totp_secret ? (
                    <Form.Item name="clear_totp_secret" valuePropName="checked" style={{ marginTop: -12 }}>
                      <Checkbox>{t('llm.genaihub.clearTotp')}</Checkbox>
                    </Form.Item>
                  ) : null}
                </>
              ) : null}
              <Form.Item name="genaihub_tier" label={t('llm.genaihub.tier')} extra={t('llm.genaihub.tierHint')}>
                <Select
                  options={[
                    ...GENAIHUB_TIERS.map((x) => ({
                      value: x.value,
                      label: t('llm.genaihub.tierOption', { tier: x.value, rpm: x.rpm, tpm: x.tpm.toLocaleString() }),
                    })),
                    { value: 'OFF', label: t('llm.genaihub.tierOff') },
                  ]}
                />
              </Form.Item>
              <Form.Item style={{ marginBottom: 12 }}>
                <Button icon={<LoginOutlined />} loading={loggingIn} onClick={handleGenaihubLogin}>
                  {loggingIn ? t('llm.genaihub.loggingIn') : t('llm.genaihub.loginAndLoad')}
                </Button>
              </Form.Item>
              <Form.Item
                name="model"
                label={t('llm.model')}
                extra={gaihModels.length ? t('llm.genaihub.modelCount', { count: gaihModels.length }) : t('llm.genaihub.modelHint')}
                rules={[
                  { required: true },
                  {
                    validator: (_, v: string) =>
                      v && v.toLowerCase().startsWith('gaih-claude')
                        ? Promise.reject(new Error(t('llm.genaihub.claudeUnsupported')))
                        : Promise.resolve(),
                  },
                  {
                    warningOnly: true,
                    validator: (_, v: string) =>
                      v && gaihModels.length && !gaihModels.some((m) => m.name === v)
                        ? Promise.reject(new Error(t('llm.genaihub.modelNotInCatalog')))
                        : Promise.resolve(),
                  },
                ]}
              >
                <Select
                  showSearch
                  options={modelOptions}
                  placeholder="gaih-gpt-5-1"
                  searchValue={modelSearch}
                  onSearch={setModelSearch}
                  onSelect={() => setModelSearch('')}
                  onOpenChange={(open) => { if (!open) setModelSearch(''); }}
                  filterOption={(input, option) => {
                    // Match only the typed text against the model name (groups have no value).
                    const value = option && 'value' in option ? String(option.value ?? '') : '';
                    return value.toLowerCase().includes(input.trim().toLowerCase());
                  }}
                  notFoundContent={t('llm.genaihub.modelHint')}
                  popupMatchSelectWidth
                />
              </Form.Item>
              {selectedNoTools ? (
                <Alert type="warning" showIcon style={{ marginBottom: 16 }} message={t('llm.genaihub.noToolsWarning')} />
              ) : null}
            </>
          )}
          {isCopilot ? null : (
            <>
              <Form.Item name="temperature" label={t('llm.temperature')}>
                <InputNumber min={0} max={2} step={0.1} style={{ width: '100%' }} />
              </Form.Item>
              <Form.Item name="max_tokens" label={t('llm.maxTokens')}>
                <InputNumber min={1} max={32768} style={{ width: '100%' }} />
              </Form.Item>
            </>
          )}
          <Form.Item name="is_default" label={t('llm.setDefault')} valuePropName="checked">
            <Switch />
          </Form.Item>
        </Form>
      </Modal>
      <CopilotLoginModal
        open={copilotModalOpen}
        onCancel={() => setCopilotModalOpen(false)}
        onReady={handleCopilotReady}
      />
    </div>
  );
}
