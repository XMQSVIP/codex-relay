import { expect, test } from '@playwright/test';
import { mockConsole } from './fixtures';

for (const width of [320, 1440]) {
  test(
    'setting help is dismissible and stays inside a ' + width + 'px viewport',
    async ({ page }) => {
      await page.setViewportSize({ width, height: 740 });
      const state = await mockConsole(page);
      await page.goto('/?view=settings');
      const card = page.getByRole('region', { name: '连接与调度', exact: true });
      const notes = card.getByRole('note');
      await expect(card.getByRole('heading', { name: '服务总并发' })).toBeVisible();
      await expect(notes).toHaveCount(0);
      for (const name of [
        '服务总并发',
        '等待队列',
        '账户亲和',
        '请求记录',
        '请求体大小上限',
        '模型降智检测',
        '模型映射',
      ]) {
        const trigger = card.getByRole('button', { name: name + '说明', exact: true });
        await trigger.evaluate((el) => el.scrollIntoView({ block: 'center' }));
        const height = (await card.boundingBox())!.height;
        await trigger.click();
        await expect(notes).toHaveCount(1);
        const note = card.getByRole('note', { name, exact: true });
        await expect(note).toBeInViewport({ ratio: 1 });
        const button = (await trigger.boundingBox())!;
        const popup = (await note.boundingBox())!;
        expect(popup.x).toBeLessThanOrEqual(button.x + button.width);
        expect(popup.x + popup.width).toBeGreaterThanOrEqual(button.x);
        const gap = Math.max(popup.y - button.y - button.height, button.y - popup.y - popup.height);
        expect(gap).toBeGreaterThanOrEqual(0);
        expect(gap).toBeLessThan(12);
        expect((await card.boundingBox())!.height).toBe(height);
        await trigger.click();
        await expect(note).toBeHidden();
      }
      const trigger = card.getByRole('button', { name: '模型映射说明' });
      await trigger.press('Enter');
      await expect(notes).toBeVisible();
      await page.keyboard.press('Escape');
      await expect(notes).toHaveCount(0);
      await expect(trigger).toBeFocused();
      await trigger.click();
      await card.getByRole('heading', { name: '模型映射' }).click();
      await expect(notes).toHaveCount(0);
      expect(state.writes).toEqual([]);
    },
  );
}

test('important feedback stays visible with all help closed', async ({ page }) => {
  await mockConsole(page);
  await page.goto('/?view=settings');
  const retention = page.getByRole('region', { name: '请求记录', exact: true });
  await retention.getByLabel('请求记录保存时长').fill('7');
  await expect(
    retention.getByText(/保存即清理过期记录，无法恢复/).filter({ visible: true }),
  ).toBeVisible();
  await page.getByLabel('等待超时（秒）').fill('301');
  await expect(page.getByText(/超时 1–300 秒/).filter({ visible: true })).toBeVisible();
  await expect(page.getByRole('note')).toHaveCount(0);
});
