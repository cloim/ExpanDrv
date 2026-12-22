// 홈페이지와 정책 페이지(site/) 배포 설정. 배포: README의 빌드 절 참고
export default {
  worker: {
    name: 'expandrv-site',
    compatibilityDate: '2026-12-01',
    domains: ['expandrv.cloimism.com'],
    workersDev: false,
    previewUrls: false,
    assets: { notFoundHandling: 'none' },
  },
};
